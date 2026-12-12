mod adapters;
use adapters::Adapters;
pub use adapters::device_report;

use std::{
    ffi::{CStr, CString, c_char, c_void},
    marker::PhantomData,
    mem,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use jlink_domain::{
    CoreRegister, DeviceMemoryMap, ErrorCode, FaultDiagnostics, FirmwareImage, FlashRegion,
    HssCapabilities, JlinkError, MemoryRegion, MemoryRegionKind, ProgramAfter,
    ProgramExecutionFacts, ProgramStage, TargetConnectionSpec, TargetInterface, TargetState,
    ValidationCheck, ValidationCheckEvidence, ValidationCheckKind, ValidationReport,
    validate_write_count,
};
use serde_json::json;
use windows_sys::Win32::{
    Foundation::{FreeLibrary, GetLastError, HMODULE},
    System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LoadLibraryExW,
    },
};

fn log_hss_boundary(message: &str) {
    log_native_boundary("hss", message);
}

// Match native calls to Windows PnP events without issuing another probe request.
fn log_native_boundary(scope: &str, message: &str) {
    use std::io::Write as _;
    use std::time::{SystemTime, UNIX_EPOCH};
    let unix_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    let _ = writeln!(
        std::io::stderr().lock(),
        "{scope} {message} unix_us={unix_us}"
    );
}

const RECOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const RUNNING_STABILITY_WINDOW: Duration = Duration::from_millis(100);
const TARGET_POLL_INTERVAL: Duration = Duration::from_millis(10);
const ICSR: u32 = 0xE000_ED04;
const CFSR: u32 = 0xE000_ED28;
const HFSR: u32 = 0xE000_ED2C;
const DFSR: u32 = 0xE000_ED30;
#[cfg(test)]
const DEMCR: u32 = 0xE000_EDFC;
#[cfg(test)]
const DEMCR_VC_HARDERR: u32 = 1 << 10;
#[cfg(test)]
const TEST_HARDFAULT_PC: u32 = 0xE000_0000;
const DEVICE_AREA_COUNT: usize = 32;
const MAX_REGISTER_COUNT: usize = 256;
const PROGRAM_CHUNK_BYTES: usize = 64 * 1024;
const PROGRAM_CHUNK_BYTES_U64: u64 = 64 * 1024;
const LOADER_RAM_PREFLIGHT_BYTES: usize = 16;
const DLL_DIAGNOSTIC_BYTES: usize = 8 * 1024;

type DllLogFn = unsafe extern "C" fn(*const c_char);
type OpenExFn = unsafe extern "C" fn(Option<DllLogFn>, Option<DllLogFn>) -> *const c_char;
type CloseFn = unsafe extern "C" fn();
type ExecCommandFn = unsafe extern "C" fn(*const c_char, *mut c_char, i32) -> i32;
type SelectTifFn = unsafe extern "C" fn(i32) -> i32;
type SetSpeedFn = unsafe extern "C" fn(i32);
type ConnectFn = unsafe extern "C" fn() -> i32;
type SelectProbeFn = unsafe extern "C" fn(u32) -> i32;
type GetSerialFn = unsafe extern "C" fn() -> i32;
type GetMaxMemBlockFn = unsafe extern "C" fn() -> u32;
type GetU32Fn = unsafe extern "C" fn() -> u32;
type GetCharFn = unsafe extern "C" fn() -> i8;
type HaltFn = unsafe extern "C" fn() -> i8;
type GoFn = unsafe extern "C" fn();
type ResetFn = unsafe extern "C" fn() -> i32;
type GetRegisterListFn = unsafe extern "C" fn(*mut u32, i32) -> i32;
type GetRegisterNameFn = unsafe extern "C" fn(i32) -> *const c_char;
type ReadRegFn = unsafe extern "C" fn(i32) -> u32;
type ReadRegsFn = unsafe extern "C" fn(*const u32, *mut u32, *mut u8, u32) -> i32;
type WriteRegFn = unsafe extern "C" fn(i32, u32) -> i8;
type StepFn = unsafe extern "C" fn() -> i8;
type ReadMemU32Fn = unsafe extern "C" fn(u32, u32, *mut u32, *mut u8) -> i32;
type ReadMemFn = unsafe extern "C" fn(u32, u32, *mut u8) -> i32;
type WriteMemFn = unsafe extern "C" fn(u32, u32, *const u8) -> i32;
type DeviceGetIndexFn = unsafe extern "C" fn(*const c_char) -> i32;
type DeviceGetInfoFn = unsafe extern "C" fn(i32, *mut DeviceInfo) -> i32;
type BeginDownloadFn = unsafe extern "C" fn(u32);
type EndDownloadFn = unsafe extern "C" fn() -> i32;
type EraseChipFn = unsafe extern "C" fn() -> i32;
#[cfg(test)]
type WriteU32Fn = unsafe extern "C" fn(u32, u32) -> i32;
type HssGetCapsFn = unsafe extern "C" fn(*mut HssCaps) -> i32;
type HssStartFn = unsafe extern "C" fn(*mut HssBlock, i32, i32, i32) -> i32;
type HssReadFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type HssStopFn = unsafe extern "C" fn() -> i32;

struct DllDiagnosticBuffer {
    bytes: [u8; DLL_DIAGNOSTIC_BYTES],
    len: usize,
    truncated: bool,
    sram_init_begin: bool,
    sram_init_end: bool,
}

impl DllDiagnosticBuffer {
    const fn new() -> Self {
        Self {
            bytes: [0; DLL_DIAGNOSTIC_BYTES],
            len: 0,
            truncated: false,
            sram_init_begin: false,
            sram_init_end: false,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.truncated = false;
        self.sram_init_begin = false;
        self.sram_init_end = false;
    }

    fn append(&mut self, label: &[u8], message: &[u8]) {
        if message.is_empty() {
            return;
        }
        // Record script reports even after the bounded text buffer fills.
        // Missing reports do not establish that target RAM was untouched.
        match message.trim_ascii() {
            b"Init SRAM Begin" => self.sram_init_begin = true,
            b"Init SRAM End" => self.sram_init_end = true,
            _ => {}
        }
        if self.len != 0 {
            self.copy_bytes(b"\n");
        }
        self.copy_bytes(label);
        self.copy_bytes(message);
    }

    fn copy_bytes(&mut self, source: &[u8]) {
        let remaining = self.bytes.len().saturating_sub(self.len);
        let count = remaining.min(source.len());
        self.bytes[self.len..self.len + count].copy_from_slice(&source[..count]);
        self.len += count;
        self.truncated |= count != source.len();
    }

    fn take(&mut self) -> Option<String> {
        if self.len == 0 && !self.truncated {
            return None;
        }
        let mut output = String::from_utf8_lossy(&self.bytes[..self.len]).into_owned();
        if self.truncated {
            output.push_str("\n[diagnostics truncated]");
        }
        self.clear();
        Some(output)
    }
}

static DLL_DIAGNOSTICS: Mutex<DllDiagnosticBuffer> = Mutex::new(DllDiagnosticBuffer::new());

unsafe extern "C" fn dll_log_callback(message: *const c_char) {
    capture_dll_diagnostic(b"log: ", message);
}

unsafe extern "C" fn dll_error_callback(message: *const c_char) {
    capture_dll_diagnostic(b"error: ", message);
}

fn capture_dll_diagnostic(label: &[u8], message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: the frozen callback ABI supplies a NUL-terminated string valid
    // for the duration of this callback.
    let message = unsafe { CStr::from_ptr(message) }.to_bytes();
    DLL_DIAGNOSTICS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .append(label, message);
}

fn reset_dll_diagnostics() {
    DLL_DIAGNOSTICS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn take_dll_diagnostics() -> Option<String> {
    DLL_DIAGNOSTICS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn attach_dll_diagnostics(mut error: JlinkError) -> JlinkError {
    if let Some(diagnostics) = take_dll_diagnostics() {
        error = error.with_detail("dll_diagnostics", serde_json::json!(diagnostics));
    }
    error
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct HssBlock {
    address: u32,
    byte_count: u32,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct HssCaps {
    max_blocks: u32,
    max_frequency_hz: u32,
    flags: u32,
    reserved: [u32; 5],
}

struct HssApi {
    get_caps: Option<HssGetCapsFn>,
    start: Option<HssStartFn>,
    read: Option<HssReadFn>,
    stop: Option<HssStopFn>,
}

impl HssApi {
    fn load(module: HMODULE) -> Self {
        Self {
            get_caps: load_optional_symbol(module, b"JLINK_HSS_GetCaps\0"),
            start: load_optional_symbol(module, b"JLINK_HSS_Start\0"),
            read: load_optional_symbol(module, b"JLINK_HSS_Read\0"),
            stop: load_optional_symbol(module, b"JLINK_HSS_Stop\0"),
        }
    }

    fn missing_exports(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.get_caps.is_none() {
            missing.push("JLINK_HSS_GetCaps");
        }
        if self.start.is_none() {
            missing.push("JLINK_HSS_Start");
        }
        if self.read.is_none() {
            missing.push("JLINK_HSS_Read");
        }
        if self.stop.is_none() {
            missing.push("JLINK_HSS_Stop");
        }
        missing
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct DeviceArea {
    address: u32,
    size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct DeviceInfo {
    size_of_struct: u32,
    name: *const c_char,
    core_id: u32,
    flash_address: u32,
    ram_address: u32,
    endian_mode: u8,
    flash_size: u32,
    ram_size: u32,
    manufacturer: *const c_char,
    flash_areas: [DeviceArea; DEVICE_AREA_COUNT],
    ram_areas: [DeviceArea; DEVICE_AREA_COUNT],
    core: u32,
}

impl Default for DeviceInfo {
    fn default() -> Self {
        Self {
            size_of_struct: u32::try_from(mem::size_of::<Self>())
                .expect("J-Link device info ABI fits u32"),
            name: ptr::null(),
            core_id: 0,
            flash_address: 0,
            ram_address: 0,
            endian_mode: 0,
            flash_size: 0,
            ram_size: 0,
            manufacturer: ptr::null(),
            flash_areas: [DeviceArea::default(); DEVICE_AREA_COUNT],
            ram_areas: [DeviceArea::default(); DEVICE_AREA_COUNT],
            core: 0,
        }
    }
}

struct Api {
    open_ex: OpenExFn,
    close: CloseFn,
    exec_command: ExecCommandFn,
    select_tif: SelectTifFn,
    set_speed: SetSpeedFn,
    connect: ConnectFn,
    select_probe: SelectProbeFn,
    get_serial: GetSerialFn,
    get_max_mem_block: Option<GetMaxMemBlockFn>,
    get_target_id: GetU32Fn,
    get_dll_version: GetU32Fn,
    is_connected: GetCharFn,
    is_halted: GetCharFn,
    halt: HaltFn,
    go: GoFn,
    reset: ResetFn,
    get_register_list: GetRegisterListFn,
    get_register_name: GetRegisterNameFn,
    read_reg: ReadRegFn,
    read_regs: ReadRegsFn,
    write_reg: WriteRegFn,
    step: StepFn,
    read_mem: ReadMemFn,
    read_mem_u32: ReadMemU32Fn,
    write_mem: WriteMemFn,
    device_get_index: DeviceGetIndexFn,
    device_get_info: DeviceGetInfoFn,
    begin_download: BeginDownloadFn,
    end_download: EndDownloadFn,
    erase_chip: EraseChipFn,
    #[cfg(test)]
    write_u32: WriteU32Fn,
    hss: HssApi,
}

impl Api {
    fn load(module: HMODULE) -> Result<Self, JlinkError> {
        Ok(Self {
            open_ex: load_symbol(module, b"JLINKARM_OpenEx\0")?,
            close: load_symbol(module, b"JLINKARM_Close\0")?,
            exec_command: load_symbol(module, b"JLINKARM_ExecCommand\0")?,
            select_tif: load_symbol(module, b"JLINKARM_TIF_Select\0")?,
            set_speed: load_symbol(module, b"JLINKARM_SetSpeed\0")?,
            connect: load_symbol(module, b"JLINKARM_Connect\0")?,
            select_probe: load_symbol(module, b"JLINKARM_EMU_SelectByUSBSN\0")?,
            get_serial: load_symbol(module, b"JLINKARM_GetSN\0")?,
            get_max_mem_block: load_optional_symbol(module, b"JLINKARM_EMU_GetMaxMemBlock\0"),
            get_target_id: load_symbol(module, b"JLINKARM_GetId\0")?,
            get_dll_version: load_symbol(module, b"JLINKARM_GetDLLVersion\0")?,
            is_connected: load_symbol(module, b"JLINKARM_IsConnected\0")?,
            is_halted: load_symbol(module, b"JLINKARM_IsHalted\0")?,
            halt: load_symbol(module, b"JLINKARM_Halt\0")?,
            go: load_symbol(module, b"JLINKARM_Go\0")?,
            reset: load_symbol(module, b"JLINKARM_Reset\0")?,
            get_register_list: load_symbol(module, b"JLINKARM_GetRegisterList\0")?,
            get_register_name: load_symbol(module, b"JLINKARM_GetRegisterName\0")?,
            read_reg: load_symbol(module, b"JLINKARM_ReadReg\0")?,
            read_regs: load_symbol(module, b"JLINKARM_ReadRegs\0")?,
            write_reg: load_symbol(module, b"JLINKARM_WriteReg\0")?,
            step: load_symbol(module, b"JLINKARM_Step\0")?,
            read_mem: load_symbol(module, b"JLINKARM_ReadMem\0")?,
            read_mem_u32: load_symbol(module, b"JLINKARM_ReadMemU32\0")?,
            write_mem: load_symbol(module, b"JLINKARM_WriteMem\0")?,
            device_get_index: load_symbol(module, b"JLINKARM_DEVICE_GetIndex\0")?,
            device_get_info: load_symbol(module, b"JLINKARM_DEVICE_GetInfo\0")?,
            begin_download: load_symbol(module, b"JLINKARM_BeginDownload\0")?,
            end_download: load_symbol(module, b"JLINKARM_EndDownload\0")?,
            erase_chip: load_symbol(module, b"JLINK_EraseChip\0")?,
            #[cfg(test)]
            write_u32: load_symbol(module, b"JLINKARM_WriteU32\0")?,
            hss: HssApi::load(module),
        })
    }
}

fn load_symbol<T: Copy>(module: HMODULE, name: &'static [u8]) -> Result<T, JlinkError> {
    // SAFETY: `module` is live and `name` is a static NUL-terminated export name.
    let symbol = unsafe { GetProcAddress(module, name.as_ptr()) }.ok_or_else(|| {
        let display = CStr::from_bytes_with_nul(name)
            .expect("static export names are NUL terminated")
            .to_string_lossy();
        JlinkError::new(
            ErrorCode::DllExportMissing,
            format!("J-Link DLL 缺少必要导出：{display}"),
            false,
        )
    })?;
    debug_assert_eq!(mem::size_of::<T>(), mem::size_of_val(&symbol));
    // SAFETY: each call site supplies the ABI exercised by the frozen 6.98a evidence.
    Ok(unsafe { mem::transmute_copy(&symbol) })
}

fn load_optional_symbol<T: Copy>(module: HMODULE, name: &'static [u8]) -> Option<T> {
    // SAFETY: `module` is live and `name` is a static NUL-terminated export name.
    let symbol = unsafe { GetProcAddress(module, name.as_ptr()) }?;
    debug_assert_eq!(mem::size_of::<T>(), mem::size_of_val(&symbol));
    // SAFETY: each HSS signature is frozen by F0-A and T-P3-ABI. Absence remains
    // local to HSS capability instead of preventing ordinary DLL use.
    Some(unsafe { mem::transmute_copy(&symbol) })
}

pub(crate) struct TargetObservation {
    pub(crate) target_id: u32,
    pub(crate) target_state: TargetState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConnectionMode {
    Device,
    RunningAttach(&'static str),
}

impl ConnectionMode {
    fn dll_device(self, configured: &str) -> &str {
        match self {
            Self::RunningAttach(core) => core,
            Self::Device => configured,
        }
    }

    fn check_attach(self, begin: bool, end: bool, state: TargetState) -> Result<(), JlinkError> {
        if matches!(self, Self::RunningAttach(_)) && (begin || end || state != TargetState::Running)
        {
            return Err(JlinkError::new(
                ErrorCode::TargetConnectFailed,
                format!(
                    "{self:?} 运行中附加失败：状态 {state:?}，SRAM 初始化报告 begin={begin}, end={end}；未执行自动恢复"
                ),
                false,
            ));
        }
        Ok(())
    }
}

/// The only owner allowed to hold the J-Link module and future function pointers.
///
/// The `Rc` marker intentionally keeps this value on one Worker thread. V1 DLL
/// calls are added as `&mut self` operations so two threads cannot enter the
/// same module through this boundary.
pub(crate) struct DllGateway {
    module: HMODULE,
    api: Api,
    opened: bool,
    adapters: Adapters,
    project_device: Result<Option<String>, JlinkError>,
    connected_spec: Option<(TargetConnectionSpec, ConnectionMode)>,
    target_id: Option<u32>,
    // Keep the exact Start allocation alive until Stop returns. Do not rely
    // on the DLL making a synchronous copy of the descriptors.
    hss_blocks: Option<Vec<HssBlock>>,
    quarantined: bool,
    path: PathBuf,
    _single_thread: PhantomData<Rc<()>>,
}

impl DllGateway {
    /// Loads one already identity-validated x64 DLL with restricted search paths.
    pub(crate) fn load(path: &Path) -> Result<Self, JlinkError> {
        let adapters = Adapters::load()?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is NUL-terminated and remains alive for the synchronous call.
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        };
        if module.is_null() {
            // SAFETY: GetLastError has no preconditions and is read immediately after failure.
            let code = unsafe { GetLastError() };
            return Err(JlinkError::new(
                ErrorCode::DllLoadFailed,
                format!(
                    "无法加载 J-Link DLL（Windows 错误 {code}）：{}",
                    path.display()
                ),
                false,
            ));
        }
        let api = match Api::load(module) {
            Ok(api) => api,
            Err(error) => {
                // SAFETY: `module` is still uniquely owned on this error path.
                let _ = unsafe { FreeLibrary(module) };
                return Err(error);
            }
        };
        Ok(Self {
            module,
            api,
            opened: false,
            adapters,
            project_device: Ok(None),
            connected_spec: None,
            target_id: None,
            hss_blocks: None,
            quarantined: false,
            path: path.to_path_buf(),
            _single_thread: PhantomData,
        })
    }

    pub(crate) fn bind_project(&mut self, captures: &Path) {
        // Freeze the policy for this Worker. Surface errors on attach so that
        // history, status and shutdown remain available without a valid rule.
        self.project_device = self.adapters.load_project(captures);
    }

    /// Reports whether this gateway currently owns a loaded module.
    pub(crate) const fn is_loaded(&self) -> bool {
        !self.module.is_null()
    }

    pub(crate) const fn is_quarantined(&self) -> bool {
        self.quarantined
    }

    /// Forbids further native calls after cleanup could not be confirmed.
    pub(crate) fn quarantine(&mut self) {
        self.quarantined = true;
        self.opened = false;
        self.connected_spec = None;
        self.target_id = None;
    }

    /// Reads and validates the exact HSS capability set needed before Start.
    pub(crate) fn hss_capabilities(&self) -> Result<HssCapabilities, JlinkError> {
        let missing_exports = self.api.hss.missing_exports();
        if !missing_exports.is_empty() {
            return Err(JlinkError::new(
                ErrorCode::DllExportMissing,
                "当前 DLL 缺少必要 HSS 导出，未启动采集",
                false,
            )
            .with_detail("missing_exports", json!(missing_exports))
            .with_detail("dll_path", json!(self.path.display().to_string()))
            .with_detail(
                "recommendation",
                json!("使用身份已冻结且包含 GetCaps/Start/Read/Stop 的 J-Link 6.98a DLL"),
            ));
        }
        let mut caps = HssCaps::default();
        let get_caps = self
            .api
            .hss
            .get_caps
            .expect("complete HSS export set contains GetCaps");
        log_hss_boundary("native_call=GetCaps boundary=enter");
        // SAFETY: `caps` is writable and the frozen 6.98a ABI was verified in F0-A.
        let result = unsafe { get_caps(&raw mut caps) };
        log_hss_boundary(&format!(
            "native_call=GetCaps boundary=return result={result}"
        ));
        if result < 0 {
            return Err(JlinkError::new(
                ErrorCode::HssUnsupported,
                format!("JLINK_HSS_GetCaps 返回失败状态 {result}"),
                false,
            )
            .with_detail("dll_path", json!(self.path.display().to_string())));
        }
        HssCapabilities::frozen_698a(
            caps.max_blocks,
            caps.max_frequency_hz,
            caps.flags,
            caps.reserved,
        )
    }

    /// Starts one validated HSS plan through the frozen 6.98a ABI.
    pub(crate) fn start_hss(
        &mut self,
        plan: &jlink_domain::HssStartPlan,
    ) -> Result<(), JlinkError> {
        if self.hss_blocks.is_some() || self.quarantined {
            return Err(JlinkError::new(
                ErrorCode::OperationConflict,
                "DLL 已持有一个活动 HSS 采集",
                true,
            ));
        }
        let mut blocks = plan
            .variables()
            .iter()
            .map(|variable| {
                Ok(HssBlock {
                    address: u32::try_from(variable.address()).map_err(|_| {
                        JlinkError::new(
                            ErrorCode::HssUnsupported,
                            "HSS 变量地址超出冻结 32-bit ABI",
                            false,
                        )
                    })?,
                    byte_count: u32::try_from(variable.byte_size()).map_err(|_| {
                        JlinkError::new(
                            ErrorCode::HssUnsupported,
                            "HSS 变量长度超出冻结 32-bit ABI",
                            false,
                        )
                    })?,
                    flags: jlink_domain::HSS_BLOCK_FLAGS_DEFAULT,
                    reserved: 0,
                })
            })
            .collect::<Result<Vec<_>, JlinkError>>()?;
        let block_count = i32::try_from(blocks.len()).map_err(|_| {
            JlinkError::new(ErrorCode::HssUnsupported, "HSS block 数量无法表示", false)
        })?;
        let period_us = i32::try_from(plan.period_us()).map_err(|_| {
            JlinkError::new(ErrorCode::HssUnsupported, "HSS period_us 无法表示", false)
        })?;
        let flags = jlink_domain::HSS_START_FLAGS_698A_MAINLINE;
        let start = self
            .api
            .hss
            .start
            .expect("HSS preflight requires the complete export set");
        reset_dll_diagnostics();
        log_hss_boundary("native_call=Start boundary=enter");
        // SAFETY: block layout and call signature are frozen by F0-A; the unique
        // gateway owns the live target and serializes every DLL call.
        let result = unsafe { start(blocks.as_mut_ptr(), block_count, period_us, flags) };
        log_hss_boundary(&format!(
            "native_call=Start boundary=return result={result}"
        ));
        if result < 0 {
            return Err(attach_dll_diagnostics(
                hss_start_error(result)
                    .with_detail("block_count", json!(block_count))
                    .with_detail("period_us", json!(period_us))
                    .with_detail("record_bytes", json!(plan.frame_layout().record_bytes())),
            ));
        }
        self.hss_blocks = Some(blocks);
        Ok(())
    }

    /// Drains currently buffered HSS bytes, including the frozen zero-return case.
    pub(crate) fn read_hss(
        &mut self,
        buffer: &mut [u8],
        record_bytes: usize,
    ) -> Result<usize, JlinkError> {
        const SENTINEL: u8 = 0xA5;
        if self.hss_blocks.is_none() || self.quarantined {
            return Err(JlinkError::new(
                ErrorCode::InvalidStateTransition,
                "HSS Read 仅允许在成功 Start 和 Stop 之间调用",
                false,
            ));
        }
        if record_bytes == 0 || record_bytes > buffer.len() {
            return Err(JlinkError::new(
                ErrorCode::FrameInvalid,
                "HSS 读取缓冲区小于一个完整帧",
                false,
            ));
        }
        // Only the first record is inspected when 6.98a returns zero. Positive
        // lengths still refer to the entire buffer supplied to the DLL.
        buffer[..record_bytes].fill(SENTINEL);
        let read = self
            .api
            .hss
            .read
            .expect("HSS preflight requires the complete export set");
        // SAFETY: `buffer` is writable for its declared length and the ABI is frozen by F0-A.
        let result = unsafe {
            read(
                buffer.as_mut_ptr().cast::<c_void>(),
                u32::try_from(buffer.len()).expect("fixed HSS buffer fits u32"),
            )
        };
        if result < 0 {
            return Err(JlinkError::new(
                ErrorCode::FrameInvalid,
                format!("JLINK_HSS_Read 返回失败状态 {result}"),
                false,
            ));
        }
        let returned = usize::try_from(result)
            .map_err(|_| JlinkError::new(ErrorCode::FrameInvalid, "HSS 返回长度无法表示", false))?;
        if returned > buffer.len() {
            return Err(JlinkError::new(
                ErrorCode::FrameInvalid,
                "JLINK_HSS_Read 返回长度超过缓冲区",
                false,
            ));
        }
        if returned == 0 && buffer[..record_bytes].iter().any(|byte| *byte != SENTINEL) {
            Ok(record_bytes)
        } else {
            Ok(returned)
        }
    }

    /// Stops the active HSS stream exactly once after the final read.
    pub(crate) fn stop_hss(&mut self) -> Result<(), JlinkError> {
        if self.hss_blocks.is_none() || self.quarantined {
            return Err(JlinkError::new(
                ErrorCode::InvalidStateTransition,
                "DLL 没有可停止的活动 HSS 采集",
                false,
            ));
        }
        let stop = self
            .api
            .hss
            .stop
            .expect("HSS preflight requires the complete export set");
        reset_dll_diagnostics();
        log_hss_boundary("native_call=Stop boundary=enter");
        // SAFETY: the unique gateway owns the matching successful Start call.
        let result = unsafe { stop() };
        log_hss_boundary(&format!("native_call=Stop boundary=return result={result}"));
        if result < 0 {
            self.quarantine();
            return Err(attach_dll_diagnostics(JlinkError::new(
                ErrorCode::TargetRecoveryFailed,
                format!("JLINK_HSS_Stop 返回失败状态 {result}"),
                false,
            )));
        }
        self.hss_blocks = None;
        // A successful public Stop does not attest to probe-side reclamation.
        self.trace_probe_memory("after_hss_stop");
        Ok(())
    }

    fn trace_probe_memory(&self, stage: &str) {
        if std::env::var_os("JLINK_MCP_TRACE_PROBE_MEMORY").as_deref() == Some("1".as_ref())
            && let Some(bytes) = probe_max_block(self.api.get_max_mem_block)
        {
            log_native_boundary(
                "target",
                &format!("stage={stage} probe_max_block_bytes={bytes}"),
            );
        }
    }

    /// Reads authoritative Flash regions from the loaded J-Link device database.
    ///
    /// This call does not open a probe or access the target. The returned ranges
    /// are therefore suitable for completing all boundary checks before a Flash
    /// side effect begins.
    pub(crate) fn device_flash_regions(
        &mut self,
        device: &str,
    ) -> Result<Vec<FlashRegion>, JlinkError> {
        let info = self.device_info(device)?;
        let regions = info
            .flash_areas
            .iter()
            .take_while(|area| area.size != 0)
            .map(|area| FlashRegion::new(u64::from(area.address), u64::from(area.size)))
            .collect::<Result<Vec<_>, _>>()?;
        if regions.is_empty() {
            return Err(JlinkError::new(
                ErrorCode::ConfigInvalid,
                "J-Link 设备数据库没有提供可验证的 Flash 区域",
                false,
            ));
        }
        Ok(regions)
    }

    /// Reads authoritative Flash and RAM regions for ordinary access classification.
    pub(crate) fn device_memory_map(
        &mut self,
        device: &str,
    ) -> Result<DeviceMemoryMap, JlinkError> {
        Self::memory_map_from_info(&self.device_info(device)?)
    }

    pub(crate) fn check_hss_read_ranges(
        &mut self,
        device: &str,
        ranges: &[jlink_domain::MemoryRange],
    ) -> Result<(), JlinkError> {
        let info = self.device_info(device)?;
        Self::check_hss_ram(&self.adapters, device, info, ranges)
    }

    fn check_hss_ram(
        adapters: &Adapters,
        device: &str,
        mut info: DeviceInfo,
        ranges: &[jlink_domain::MemoryRange],
    ) -> Result<(), JlinkError> {
        let policy = adapters.adjust_hss_read_ram(device, &mut info);
        let describe = |error: JlinkError| {
            let banks: Vec<_> = info
                .ram_areas
                .iter()
                .take_while(|a| a.size != 0)
                .map(|a| json!({"address":format!("0x{:X}", a.address), "length":a.size}))
                .collect();
            error
                .with_detail("device", json!(device))
                .with_detail("hss_ram_policy", json!(policy))
                .with_detail("hss_ram_banks", json!(banks))
        };
        let map = Self::memory_map_from_info(&info).map_err(describe)?;
        for &range in ranges {
            let error = match map.classify(range) {
                Ok(MemoryRegionKind::Ram) => continue,
                Ok(_) => JlinkError::new(
                    ErrorCode::AddressOutOfRange,
                    "原始地址 HSS 范围不在有效 RAM 分区内，请核对当前链接配置和工程适配",
                    false,
                ),
                Err(error) => error,
            };
            return Err(describe(error)
                .with_detail("address", json!(format!("0x{:X}", range.address())))
                .with_detail("length", json!(range.length())));
        }
        Ok(())
    }

    fn memory_map_from_info(info: &DeviceInfo) -> Result<DeviceMemoryMap, JlinkError> {
        let mut regions = Vec::new();
        regions.extend(
            info.flash_areas
                .iter()
                .take_while(|area| area.size != 0)
                .map(|area| {
                    MemoryRegion::new(
                        u64::from(area.address),
                        u64::from(area.size),
                        MemoryRegionKind::Flash,
                    )
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
        regions.extend(
            info.ram_areas
                .iter()
                .take_while(|area| area.size != 0)
                .map(|area| {
                    MemoryRegion::new(
                        u64::from(area.address),
                        u64::from(area.size),
                        MemoryRegionKind::Ram,
                    )
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
        if !regions
            .iter()
            .any(|region| region.kind() == MemoryRegionKind::Flash)
            || !regions
                .iter()
                .any(|region| region.kind() == MemoryRegionKind::Ram)
        {
            return Err(JlinkError::new(
                ErrorCode::ConfigInvalid,
                "J-Link 设备数据库没有同时提供 Flash 和 RAM 区域",
                false,
            ));
        }
        DeviceMemoryMap::new(regions)
    }

    fn checked_device_info(
        &mut self,
        device: &str,
        mode: ConnectionMode,
    ) -> Result<DeviceInfo, JlinkError> {
        let chip = self.device_info(device)?;
        if let ConnectionMode::RunningAttach(core) = mode {
            let generic = self.device_info(core)?;
            // Compare database core types, not the optional target-specific core_id.
            if chip.core == 0 || chip.core != generic.core {
                return Err(JlinkError::new(
                    ErrorCode::ConfigInvalid,
                    format!("设备库无法确认 {device} 与 {core} 的内核一致"),
                    false,
                ));
            }
        }
        Ok(chip)
    }

    fn device_info(&mut self, device: &str) -> Result<DeviceInfo, JlinkError> {
        let device_name = device;
        let device = CString::new(device).map_err(|_| {
            JlinkError::new(
                ErrorCode::ConfigInvalid,
                "target.device 包含 NUL 字符",
                false,
            )
        })?;
        // SAFETY: `device` is NUL-terminated and this no-target DLL call is
        // serialized by the unique gateway.
        let index = unsafe { (self.api.device_get_index)(device.as_ptr()) };
        if index < 0 {
            return Err(JlinkError::new(
                ErrorCode::ConfigInvalid,
                "J-Link 设备数据库中不存在配置的 target.device",
                false,
            )
            .with_detail("device", json!(device_name))
            .with_detail("dll_path", json!(self.path))
            .with_detail("recommendation", json!("Install the matching vendor device package for this DLL or select a DLL that supports the configured device; no device-selection dialog was opened")));
        }
        let mut info = DeviceInfo::default();
        // SAFETY: the size-versioned structure matches the frozen x64 ABI and
        // remains writable for the synchronous call.
        let result = unsafe { (self.api.device_get_info)(index, &raw mut info) };
        if result != 0 {
            return Err(JlinkError::new(
                ErrorCode::ConfigInvalid,
                format!("JLINKARM_DEVICE_GetInfo 返回 {result}"),
                false,
            ));
        }
        Ok(info)
    }

    /// Programs every normalized image segment through J-Link's device algorithm.
    ///
    /// The caller must validate all segments against [`Self::device_flash_regions`]
    /// before invoking this method. Any failure after `BeginDownload` is reported
    /// as execution-uncertain because target side effects may already exist.
    pub(crate) fn program_image(
        &mut self,
        image: &FirmwareImage,
        loader_ram: MemoryRegion,
        facts: &mut ProgramExecutionFacts,
    ) -> Result<(), JlinkError> {
        reset_dll_diagnostics();
        self.prepare_flash_operation(facts)
            .map_err(attach_dll_diagnostics)?;
        facts.last_trusted_target_state = Some(TargetState::Halted);
        facts.advance(
            ProgramStage::TargetPreparation,
            ProgramStage::LoaderRamPreflight,
        );
        self.preflight_loader_ram(loader_ram, facts)?;
        facts.advance(
            ProgramStage::LoaderRamPreflight,
            ProgramStage::BeginDownload,
        );
        facts.dispatch_side_effect();
        // SAFETY: the connected target is uniquely owned and flags=0 selects the
        // frozen default download behavior.
        unsafe { (self.api.begin_download)(0) };
        facts.advance(ProgramStage::BeginDownload, ProgramStage::SegmentCommit);
        let write_result = image.segments().iter().try_for_each(|segment| {
            self.write_download_bytes(segment.address(), segment.data(), facts)
        });
        let end_download = self.api.end_download;
        finish_download_after_segments(
            write_result,
            facts,
            ProgramStage::VerifyPreparation,
            "JLINKARM_EndDownload",
            || {
                // SAFETY: all segment writes completed and this transaction owns
                // the matching BeginDownload call.
                unsafe { end_download() }
            },
        )
    }

    /// Erases all always-present device Flash banks through the J-Link algorithm.
    pub(crate) fn erase_chip(
        &mut self,
        loader_ram: MemoryRegion,
        facts: &mut ProgramExecutionFacts,
    ) -> Result<(), JlinkError> {
        reset_dll_diagnostics();
        self.prepare_flash_operation(facts)
            .map_err(attach_dll_diagnostics)?;
        facts.last_trusted_target_state = Some(TargetState::Halted);
        facts.advance(
            ProgramStage::TargetPreparation,
            ProgramStage::LoaderRamPreflight,
        );
        self.preflight_loader_ram(loader_ram, facts)?;
        facts.advance(
            ProgramStage::LoaderRamPreflight,
            ProgramStage::SegmentCommit,
        );
        facts.dispatch_side_effect();
        // SAFETY: the connected target is uniquely owned by this gateway.
        let result = unsafe { (self.api.erase_chip)() };
        if result < 0 {
            return Err(attach_dll_diagnostics(
                JlinkError::new(
                    ErrorCode::ExecutionUncertain,
                    format!("JLINK_EraseChip returned {result}"),
                    false,
                )
                .with_detail("dll_return_code", json!(result)),
            ));
        }
        let _ = take_dll_diagnostics();
        facts.flash_modified = jlink_domain::FlashModifiedState::True;
        facts.advance(ProgramStage::SegmentCommit, ProgramStage::FinalState);
        Ok(())
    }

    /// Erases one validated byte range using J-Link's Flash read-modify-write path.
    ///
    /// Writing erased bytes within a download transaction delegates sector erase
    /// and preservation of bytes outside the requested range to the selected
    /// device algorithm. Hardware evidence must confirm this behavior for each
    /// frozen DLL/device fingerprint before release.
    pub(crate) fn erase_range(
        &mut self,
        address: u64,
        length: u64,
        loader_ram: MemoryRegion,
        facts: &mut ProgramExecutionFacts,
    ) -> Result<(), JlinkError> {
        reset_dll_diagnostics();
        self.prepare_flash_operation(facts)
            .map_err(attach_dll_diagnostics)?;
        facts.last_trusted_target_state = Some(TargetState::Halted);
        facts.advance(
            ProgramStage::TargetPreparation,
            ProgramStage::LoaderRamPreflight,
        );
        self.preflight_loader_ram(loader_ram, facts)?;
        facts.advance(
            ProgramStage::LoaderRamPreflight,
            ProgramStage::BeginDownload,
        );
        facts.dispatch_side_effect();
        // SAFETY: the connected target is uniquely owned and flags=0 selects the
        // frozen default download behavior.
        unsafe { (self.api.begin_download)(0) };
        facts.advance(ProgramStage::BeginDownload, ProgramStage::SegmentCommit);
        let erased = vec![0xff_u8; PROGRAM_CHUNK_BYTES];
        let mut remaining = length;
        let mut current = address;
        let write_result: Result<(), JlinkError> = (|| {
            while remaining > 0 {
                let count = usize::try_from(remaining.min(PROGRAM_CHUNK_BYTES_U64))
                    .map_err(|_| execution_uncertain_error("范围擦除块长度无法表示为 usize"))?;
                self.write_download_bytes(current, &erased[..count], facts)?;
                let count = u64::try_from(count)
                    .map_err(|_| execution_uncertain_error("范围擦除块长度无法表示为 u64"))?;
                current = current
                    .checked_add(count)
                    .ok_or_else(|| execution_uncertain_error("范围擦除地址溢出"))?;
                remaining -= count;
            }
            Ok(())
        })();
        let end_download = self.api.end_download;
        finish_download_after_segments(
            write_result,
            facts,
            ProgramStage::FinalState,
            "range erase JLINKARM_EndDownload",
            || {
                // SAFETY: all range chunks completed and this transaction owns
                // the matching BeginDownload call.
                unsafe { end_download() }
            },
        )
    }

    /// Reads one complete target range without truncation.
    pub(crate) fn read_bytes(
        &mut self,
        address: u64,
        length: usize,
    ) -> Result<Vec<u8>, JlinkError> {
        let mut output = vec![0_u8; length];
        let mut offset = 0_usize;
        while offset < length {
            let count = (length - offset).min(PROGRAM_CHUNK_BYTES);
            let offset_u64 = u64::try_from(offset).map_err(|_| {
                JlinkError::new(ErrorCode::ValueInvalid, "目标读取偏移无法表示", false)
            })?;
            let current = address.checked_add(offset_u64).ok_or_else(|| {
                JlinkError::new(ErrorCode::AddressOutOfRange, "目标读取地址溢出", false)
            })?;
            let current = u32::try_from(current).map_err(|_| {
                JlinkError::new(
                    ErrorCode::AddressOutOfRange,
                    "目标读取地址超出 Cortex-M 地址范围",
                    false,
                )
            })?;
            let count_u32 = u32::try_from(count).expect("fixed read chunk fits u32");
            // SAFETY: the output slice is writable for `count` bytes and the
            // connected target is uniquely owned by this gateway.
            let result =
                unsafe { (self.api.read_mem)(current, count_u32, output[offset..].as_mut_ptr()) };
            validate_read_mem_result(current, count, result)?;
            offset += count;
        }
        Ok(output)
    }

    /// Writes one complete ordinary RAM or MMIO range and rejects short writes.
    pub(crate) fn write_bytes(&mut self, address: u64, bytes: &[u8]) -> Result<(), JlinkError> {
        let mut offset = 0_usize;
        while offset < bytes.len() {
            let count = (bytes.len() - offset).min(PROGRAM_CHUNK_BYTES);
            let offset_u64 = u64::try_from(offset).map_err(|_| {
                JlinkError::new(ErrorCode::ValueInvalid, "内存写入偏移无法表示", false)
            })?;
            let current = address.checked_add(offset_u64).ok_or_else(|| {
                JlinkError::new(ErrorCode::AddressOutOfRange, "内存写入地址溢出", false)
            })?;
            let current_u32 = u32::try_from(current).map_err(|_| {
                JlinkError::new(
                    ErrorCode::AddressOutOfRange,
                    "内存写入地址超出 Cortex-M 地址范围",
                    false,
                )
            })?;
            let count_u32 = u32::try_from(count).expect("fixed write chunk fits u32");
            // SAFETY: the input slice is readable for `count` bytes and the
            // connected target is uniquely owned by this gateway.
            let result =
                unsafe { (self.api.write_mem)(current_u32, count_u32, bytes[offset..].as_ptr()) };
            if let Err(mut error) = validate_write_count(current, count, result) {
                let actual_in_chunk = usize::try_from(result.max(0)).unwrap_or(0).min(count);
                let actual_total = offset.saturating_add(actual_in_chunk);
                error = error
                    .with_detail("requested_length", serde_json::json!(bytes.len()))
                    .with_detail("actual_length", serde_json::json!(actual_total));
                return Err(error);
            }
            offset += count;
        }
        Ok(())
    }

    /// Applies the explicit successful post-program target state.
    pub(crate) fn apply_program_after(
        &mut self,
        after: ProgramAfter,
    ) -> Result<TargetState, JlinkError> {
        let (actual, expected) = match after {
            ProgramAfter::None => (self.observe_target_state()?, None),
            ProgramAfter::ResetHalt => (self.reset_halt_and_observe()?, Some(TargetState::Halted)),
            ProgramAfter::ResetRun => (self.reset_run_and_observe()?, Some(TargetState::Running)),
        };
        if expected.is_some_and(|expected| actual != expected) {
            return Err(target_recovery_error(format!(
                "烧录后状态不符合请求：after={after:?}，实际={actual:?}"
            )));
        }
        Ok(actual)
    }

    /// Only called after mutation-specific image/range checks. Never retry a lost
    /// connection or let the device script initialize RAM while the core runs.
    pub(crate) fn select_program_device(
        &mut self,
        spec: &TargetConnectionSpec,
        facts: &mut ProgramExecutionFacts,
    ) -> Result<bool, JlinkError> {
        let Some((current, mode)) = &self.connected_spec else {
            return Err(target_connection_error("烧录前没有活动连接"));
        };
        if current != spec || self.hss_blocks.is_some() || self.quarantined {
            return Err(target_connection_error(
                "烧录连接与活动目标不一致或网关不可切换",
            ));
        }
        if *mode == ConnectionMode::Device {
            return Ok(false);
        }
        let previous_id = self.target_id;
        self.device_info(spec.device())?;
        if previous_id.is_none() || !self.is_connected()? {
            return Err(target_connection_error("烧录前目标已失联，未尝试重连"));
        }
        facts.dispatch_non_flash_side_effect();
        require_flash_reset_halted(self.halt_and_observe()?)?;
        self.close_target();
        let observed = self.open_with_mode(spec, ConnectionMode::Device)?;
        if Some(observed.target_id) != previous_id {
            return Err(target_connection_error("切换烧录配置后目标 ID 发生变化"));
        }
        require_flash_reset_halted(observed.target_state)?;
        Ok(true)
    }

    fn prepare_flash_operation(
        &mut self,
        facts: &mut ProgramExecutionFacts,
    ) -> Result<(), JlinkError> {
        if !matches!(self.connected_spec, Some((_, ConnectionMode::Device)))
            || !self.is_connected()?
        {
            return Err(target_connection_error(
                "Flash 操作要求同一 DLL 会话已确认具体器件选择和目标连接",
            ));
        }
        facts.dispatch_non_flash_side_effect();
        self.reset_halt_for_flash()
    }

    fn preflight_loader_ram(
        &mut self,
        loader_ram: MemoryRegion,
        facts: &mut ProgramExecutionFacts,
    ) -> Result<(), JlinkError> {
        if loader_ram.kind() != MemoryRegionKind::Ram || loader_ram.length() == 0 {
            return Err(JlinkError::new(
                ErrorCode::ConfigInvalid,
                "profile.loader_ram must be a non-empty RAM region",
                false,
            ));
        }
        let length = usize::try_from(loader_ram.length().min(LOADER_RAM_PREFLIGHT_BYTES as u64))
            .expect("preflight length is bounded");
        let address = loader_ram.address();
        let original = self.read_bytes(address, length)?;
        let pattern = original.iter().map(|byte| byte ^ 0xA5).collect::<Vec<_>>();
        facts.dispatch_non_flash_side_effect();
        if let Err(error) = self.write_bytes(address, &pattern) {
            let restored = self.restore_loader_ram(address, &original);
            return Err(error
                .with_detail("loader_ram_restored", json!(restored))
                .with_detail("flash_modified", json!(false)));
        }
        match self.read_bytes(address, length) {
            Ok(actual) if actual == pattern => {}
            Ok(_) => {
                let restored = self.restore_loader_ram(address, &original);
                return Err(JlinkError::new(
                    ErrorCode::VerifyFailed,
                    "Loader RAM preflight pattern readback did not match",
                    false,
                )
                .with_detail("loader_ram_restored", json!(restored))
                .with_detail("flash_modified", json!(false)));
            }
            Err(error) => {
                let restored = self.restore_loader_ram(address, &original);
                return Err(error
                    .with_detail("loader_ram_restored", json!(restored))
                    .with_detail("flash_modified", json!(false)));
            }
        }
        if !self.restore_loader_ram(address, &original) {
            return Err(JlinkError::new(
                ErrorCode::ExecutionUncertain,
                "Loader RAM preflight could not restore and verify the original bytes",
                false,
            )
            .with_detail("loader_ram_restored", json!(false))
            .with_detail("flash_modified", json!(false)));
        }
        Ok(())
    }

    fn restore_loader_ram(&mut self, address: u64, original: &[u8]) -> bool {
        self.write_bytes(address, original).is_ok()
            && self
                .read_bytes(address, original.len())
                .is_ok_and(|actual| actual == original)
    }

    /// Establishes the deterministic halted boundary required around Flash work.
    pub(crate) fn reset_halt_for_flash(&mut self) -> Result<(), JlinkError> {
        require_flash_reset_halted(self.reset_halt_and_observe()?)
    }

    fn write_download_bytes(
        &mut self,
        address: u64,
        bytes: &[u8],
        facts: &mut ProgramExecutionFacts,
    ) -> Result<(), JlinkError> {
        let mut offset = 0_usize;
        while offset < bytes.len() {
            let count = (bytes.len() - offset).min(PROGRAM_CHUNK_BYTES);
            let offset_u64 = u64::try_from(offset)
                .map_err(|_| execution_uncertain_error("Flash 写入偏移无法表示"))?;
            let current = address
                .checked_add(offset_u64)
                .ok_or_else(|| execution_uncertain_error("Flash 写入地址溢出"))?;
            let current = u32::try_from(current)
                .map_err(|_| execution_uncertain_error("Flash 写入地址超出 u32"))?;
            let count_u32 = u32::try_from(count).expect("fixed write chunk fits u32");
            // SAFETY: the input slice is readable for `count` bytes and the
            // download transaction is uniquely owned by this gateway.
            let result =
                unsafe { (self.api.write_mem)(current, count_u32, bytes[offset..].as_ptr()) };
            if result != i32::try_from(count).expect("fixed write chunk fits i32") {
                return Err(JlinkError::new(
                    ErrorCode::ExecutionUncertain,
                    format!("JLINKARM_WriteMem(0x{current:08X}, {count}) returned {result}"),
                    false,
                )
                .with_detail("dll_return_code", json!(result))
                .with_detail("address", json!(format!("0x{current:08X}")))
                .with_detail("length", json!(count)));
            }
            facts.submit(u64::from(current), u64::from(count_u32));
            offset += count;
        }
        Ok(())
    }

    /// Opens the configured probe and target without applying recovery policy.
    pub(crate) fn open_target(
        &mut self,
        spec: &TargetConnectionSpec,
    ) -> Result<TargetObservation, JlinkError> {
        let mode = self
            .adapters
            .project_mode(spec.device(), &self.project_device)?;
        self.open_with_mode(spec, mode)
    }

    fn open_with_mode(
        &mut self,
        spec: &TargetConnectionSpec,
        mode: ConnectionMode,
    ) -> Result<TargetObservation, JlinkError> {
        spec.validate()?;
        if self.opened || self.quarantined {
            return Err(JlinkError::new(
                ErrorCode::OperationConflict,
                "Worker 已持有一个活动目标，切换前必须断开",
                true,
            ));
        }
        // Unknown names can open a modal picker in older DLLs despite SuppressGUI.
        // Validate against this DLL's database before opening or selecting a probe.
        self.checked_device_info(spec.device(), mode)?;
        self.exec_command("SuppressGUI = 1")?;
        // SAFETY: the unique gateway serializes calls using the frozen 6.98a ABI.
        let selected = unsafe { (self.api.select_probe)(spec.probe_serial()) };
        if selected < 0 {
            return Err(target_connection_error(format!(
                "无法选择探针 {}：JLINKARM_EMU_SelectByUSBSN 返回 {selected}",
                spec.probe_serial()
            )));
        }
        reset_dll_diagnostics();
        // SAFETY: both callbacks match the frozen 6.98a callback ABI and only
        // append bytes to a fixed-capacity diagnostic buffer without DLL reentry.
        let open_error =
            unsafe { (self.api.open_ex)(Some(dll_log_callback), Some(dll_error_callback)) };
        if !open_error.is_null() {
            // SAFETY: a non-null OpenEx result is a DLL-owned NUL-terminated
            // error string valid at least until the synchronous call returns.
            let message = unsafe { CStr::from_ptr(open_error) }.to_string_lossy();
            return Err(attach_dll_diagnostics(target_connection_error(format!(
                "JLINKARM_OpenEx 失败：{message}"
            ))));
        }
        self.opened = true;
        let result = self.configure_open_target(spec, mode);
        if result.is_err() {
            self.close_target();
        }
        result
    }

    fn configure_open_target(
        &mut self,
        spec: &TargetConnectionSpec,
        mode: ConnectionMode,
    ) -> Result<TargetObservation, JlinkError> {
        self.exec_command("SetRestartOnClose = 0")?;
        self.exec_command("SetSkipDebugDeInit = 1")?;
        self.exec_command("HideDeviceSelection = 1")?;
        self.exec_command(&format!("device = {}", mode.dll_device(spec.device())))?;
        log_native_boundary("target", &format!("connection_mode={mode:?}"));
        let interface = match spec.interface() {
            TargetInterface::Swd => 1,
            TargetInterface::Jtag => 0,
        };
        // SAFETY: the unique gateway serializes calls using the frozen 6.98a ABI.
        let selected = unsafe { (self.api.select_tif)(interface) };
        if selected < 0 {
            return Err(target_connection_error(format!(
                "JLINKARM_TIF_Select 返回 {selected}"
            )));
        }
        let speed = i32::try_from(spec.speed_khz()).map_err(|_| {
            JlinkError::new(
                ErrorCode::ConfigInvalid,
                "target.speed_khz 超出 J-Link 接口范围",
                false,
            )
        })?;
        // SAFETY: the unique gateway serializes calls using the frozen 6.98a ABI.
        unsafe { (self.api.set_speed)(speed) };
        reset_dll_diagnostics();
        log_native_boundary("target", "native_call=Connect boundary=enter");
        // SAFETY: the unique gateway serializes calls using the frozen 6.98a ABI.
        let connected = unsafe { (self.api.connect)() };
        let (begin, end) = {
            let log = DLL_DIAGNOSTICS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (log.sram_init_begin, log.sram_init_end)
        };
        log_native_boundary(
            "target",
            &format!(
                "native_call=Connect boundary=return result={connected} sram_init_begin_reported={begin} sram_init_end_reported={end}"
            ),
        );
        if connected < 0 {
            let error = attach_dll_diagnostics(connect_error(connected));
            return Err(diagnose_connect_memory(error, self.api.get_max_mem_block));
        }
        if !self.is_connected().map_err(attach_dll_diagnostics)? {
            return Err(attach_dll_diagnostics(target_connection_error(
                "JLINKARM_Connect 已返回，但 JLINKARM_IsConnected 未确认连接",
            )));
        }
        self.confirm_probe_serial(spec.probe_serial())?;
        // SAFETY: the target connection is active and the getter has no arguments.
        let target_id = unsafe { (self.api.get_target_id)() };
        if target_id == 0 {
            return Err(target_connection_error("JLINKARM_GetId 返回零"));
        }
        let target_state = self.observe_target_state()?;
        mode.check_attach(begin, end, target_state)?;
        self.connected_spec = Some((spec.clone(), mode));
        self.target_id = Some(target_id);
        self.trace_probe_memory("after_connect");
        Ok(TargetObservation {
            target_id,
            target_state,
        })
    }

    fn confirm_probe_serial(&self, expected: u32) -> Result<(), JlinkError> {
        // Initial identification shares the Connect diagnostic window. A later
        // validation is an independent check and must not inherit old messages.
        if self.connected_spec.is_some() {
            reset_dll_diagnostics();
        }
        log_native_boundary("target", "native_call=GetSN boundary=enter");
        // SAFETY: the active gateway serializes this no-argument signed getter.
        let result = unsafe { (self.api.get_serial)() };
        // Preserve negative status codes without logging the probe identifier.
        let identity = validate_probe_serial(expected, result);
        let outcome = if result < 0 {
            result.to_string()
        } else if identity.is_ok() {
            "match".to_owned()
        } else {
            "mismatch".to_owned()
        };
        log_native_boundary(
            "target",
            &format!("native_call=GetSN boundary=return result={outcome}"),
        );
        identity.map_err(attach_dll_diagnostics)?;
        reset_dll_diagnostics();
        Ok(())
    }

    /// Closes the target and clears all gateway-local session facts.
    pub(crate) fn close_target(&mut self) {
        if self.quarantined {
            return;
        }
        if self.hss_blocks.is_some()
            && let Err(error) = self.stop_hss()
        {
            eprintln!("HSS 安全停止失败，跳过后续目标 DLL 调用：{error}");
            return;
        }
        if self.opened {
            log_native_boundary("target", "native_call=Close boundary=enter");
            // SAFETY: the matching open handle is owned by this gateway.
            unsafe { (self.api.close)() };
            log_native_boundary("target", "native_call=Close boundary=return");
        }
        self.opened = false;
        self.connected_spec = None;
        self.target_id = None;
    }

    /// Returns whether the DLL still reports the target connection as active.
    pub(crate) fn is_connected(&self) -> Result<bool, JlinkError> {
        // SAFETY: the getter has no arguments and is serialized by the gateway.
        let connected = unsafe { (self.api.is_connected)() };
        if connected < 0 {
            return Err(target_connection_error(format!(
                "JLINKARM_IsConnected 返回 {connected}"
            )));
        }
        Ok(connected > 0)
    }

    /// Observes running, halted, or `HardFault` without changing target state.
    pub(crate) fn observe_target_state(&self) -> Result<TargetState, JlinkError> {
        if !self.opened || !self.is_connected()? {
            return Ok(TargetState::Unknown);
        }
        // SAFETY: the target connection is active and the getter has no arguments.
        let halted = unsafe { (self.api.is_halted)() };
        if halted < 0 {
            return Err(target_connection_error(format!(
                "JLINKARM_IsHalted 返回 {halted}"
            )));
        }
        classify_observed_target_state(halted > 0, || self.read_word(ICSR))
    }

    /// Returns the register indices and names reported by the active target.
    pub(crate) fn register_entries(&self) -> Result<Vec<(u32, String)>, JlinkError> {
        if !self.opened || !self.is_connected()? {
            return Err(target_connection_error("读取寄存器目录要求已建立目标连接"));
        }
        let mut indices = [0_u32; MAX_REGISTER_COUNT];
        let capacity = i32::try_from(indices.len()).expect("register capacity fits i32");
        // SAFETY: the buffer is writable for `capacity` indices and the active
        // target owns the register catalog for this serialized DLL session.
        let count = unsafe { (self.api.get_register_list)(indices.as_mut_ptr(), capacity) };
        if count < 0 {
            return Err(target_connection_error(format!(
                "JLINKARM_GetRegisterList 返回 {count}"
            )));
        }
        let count = usize::try_from(count).expect("non-negative register count fits usize");
        if count > indices.len() {
            return Err(target_connection_error(format!(
                "J-Link 寄存器数量 {count} 超过固定上限 {}",
                indices.len()
            )));
        }
        indices[..count]
            .iter()
            .copied()
            .map(|index| {
                let name_index = i32::try_from(index).map_err(|_| {
                    target_connection_error(format!(
                        "J-Link 寄存器索引 {index} 超出冻结名称接口范围"
                    ))
                })?;
                // SAFETY: `index` came from the active target's register list.
                let name = unsafe { (self.api.get_register_name)(name_index) };
                if name.is_null() {
                    return Err(target_connection_error(format!(
                        "JLINKARM_GetRegisterName({index}) 返回空指针"
                    )));
                }
                // SAFETY: J-Link owns the NUL-terminated name for the loaded DLL lifetime.
                let name = unsafe { CStr::from_ptr(name) }
                    .to_string_lossy()
                    .into_owned();
                if name.is_empty() {
                    return Err(target_connection_error(format!(
                        "JLINKARM_GetRegisterName({index}) 返回空名称"
                    )));
                }
                Ok((index, name))
            })
            .collect()
    }

    fn register_index(&self, register: CoreRegister) -> Result<u32, JlinkError> {
        self.register_entries()?
            .into_iter()
            .find_map(|(index, name)| (name == register.jlink_name()).then_some(index))
            .ok_or_else(|| {
                JlinkError::new(
                    ErrorCode::RegisterNotFound,
                    format!("当前目标不支持核心寄存器 {}", register.canonical_name()),
                    false,
                )
                .with_detail("register", serde_json::json!(register.canonical_name()))
            })
    }

    /// Reads one target-supported canonical core register without truncation.
    pub(crate) fn read_register(&mut self, register: CoreRegister) -> Result<u32, JlinkError> {
        let index = self.register_index(register)?;
        let mut value = 0_u32;
        let mut status = u8::MAX;
        // SAFETY: all buffers hold one element and the unique gateway owns the
        // active target session for the complete call.
        let result =
            unsafe { (self.api.read_regs)(&raw const index, &raw mut value, &raw mut status, 1) };
        if result < 0 {
            return Err(target_connection_error(format!(
                "JLINKARM_ReadRegs({}) 返回 {result}",
                register.canonical_name()
            )));
        }
        if status != 0 {
            let target_state = self.observe_target_state().map_err(|error| {
                error
                    .with_detail("register", serde_json::json!(register.canonical_name()))
                    .with_detail("dll_status", serde_json::json!(status))
            })?;
            return Err(classify_register_read_failure(
                register,
                status,
                target_state,
            ));
        }
        Ok(value)
    }

    /// Writes one target-supported canonical core register.
    pub(crate) fn write_register(
        &mut self,
        register: CoreRegister,
        value: u32,
    ) -> Result<(), JlinkError> {
        register.ensure_writable()?;
        let index = self.register_index(register)?;
        let write_index = i32::try_from(index).map_err(|_| {
            target_connection_error(format!("J-Link 寄存器索引 {index} 超出冻结写入接口范围"))
        })?;
        // SAFETY: the register index came from the active target catalog and
        // the unique gateway serializes the frozen two-argument ABI.
        let status = unsafe { (self.api.write_reg)(write_index, value) };
        if status != 0 {
            return Err(execution_uncertain_error(format!(
                "JLINKARM_WriteReg({}, 0x{value:08X}) 返回 {status}，寄存器可能已改变",
                register.canonical_name()
            ))
            .with_detail("register", serde_json::json!(register.canonical_name()))
            .with_detail("dll_status", serde_json::json!(status)));
        }
        Ok(())
    }

    /// Injects a real Cortex-M `HardFault` without modifying target Flash.
    ///
    /// This entry point only exists in test builds. It preserves the current
    /// debug exception control value for mandatory cleanup and uses the ARM
    /// frozen DLL register API to change PC while the connected core is halted.
    /// Any failed injection attempts an immediate safe restoration.
    #[cfg(test)]
    pub(crate) fn inject_hardfault_for_test(&mut self) -> Result<u32, JlinkError> {
        if self.observe_target_state()? != TargetState::Running {
            return Err(test_injection_error(
                "HardFault 注入要求同一 gateway 会话中的目标已稳定运行",
            ));
        }
        let original_demcr = self.read_word(DEMCR)?;
        let injection = self.perform_hardfault_injection(original_demcr);
        if let Err(error) = injection {
            return match self.finish_hardfault_injection_for_test(original_demcr) {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(test_injection_error(format!(
                    "HardFault 注入失败且安全恢复失败：{error}；{cleanup_error}"
                ))),
            };
        }
        Ok(original_demcr)
    }

    /// Restores debug exception control and leaves the target stably running.
    ///
    /// The cleanup attempts both restoration and run recovery even when one
    /// operation fails so an ignored hardware test cannot silently strand the
    /// target in a debug exception.
    #[cfg(test)]
    pub(crate) fn finish_hardfault_injection_for_test(
        &mut self,
        original_demcr: u32,
    ) -> Result<(), JlinkError> {
        let restore_result = self.write_test_word(DEMCR, original_demcr);
        let running_result = match self.observe_target_state() {
            Ok(TargetState::Running) => Ok(TargetState::Running),
            Ok(_) | Err(_) => self.reset_run_and_observe(),
        };
        match (restore_result, running_result) {
            (Ok(()), Ok(TargetState::Running)) => Ok(()),
            (restore, running) => Err(test_injection_error(format!(
                "测试清理未能确认安全状态：DEMCR={restore:?}，target={running:?}"
            ))),
        }
    }

    #[cfg(test)]
    fn perform_hardfault_injection(&mut self, original_demcr: u32) -> Result<(), JlinkError> {
        // SAFETY: the unique test gateway owns the connected target and the
        // frozen 6.98a no-argument Halt ABI was exercised in F0-A.
        let halt_status = unsafe { (self.api.halt)() };
        self.wait_until_halted().map_err(|error| {
            error.with_detail("dll_halt_status", serde_json::json!(halt_status))
        })?;
        self.write_test_word(DEMCR, original_demcr | DEMCR_VC_HARDERR)?;
        // SAFETY: the frozen 6.98a export disassembly confirms two 32-bit
        // arguments and a byte return. Register 15 is the Cortex-M PC.
        let write_result = unsafe { (self.api.write_reg)(15, TEST_HARDFAULT_PC) };
        // SAFETY: register 15 is the Cortex-M PC in the frozen read ABI.
        let pc = unsafe { (self.api.read_reg)(15) };
        if pc != TEST_HARDFAULT_PC {
            return Err(test_injection_error(format!(
                "测试 PC 写入不一致：期望 0x{TEST_HARDFAULT_PC:08X}，实际 0x{pc:08X}，WriteReg 返回 {write_result}"
            )));
        }

        // SAFETY: the gateway is the unique owner and the core is halted.
        unsafe { (self.api.go)() };
        let started = Instant::now();
        loop {
            match self.observe_target_state()? {
                TargetState::HardFault => return Ok(()),
                TargetState::Running | TargetState::Halted | TargetState::Unknown => {}
            }
            if started.elapsed() >= RECOVERY_TIMEOUT {
                return Err(test_injection_error("目标未在两秒内进入可观察的 HardFault"));
            }
            thread::sleep(TARGET_POLL_INTERVAL);
        }
    }

    fn wait_until_halted(&self) -> Result<(), JlinkError> {
        let started = Instant::now();
        loop {
            // SAFETY: the target is connected and the getter is serialized.
            let halted = unsafe { (self.api.is_halted)() };
            if halted > 0 {
                return Ok(());
            }
            if halted < 0 {
                return Err(target_recovery_error(format!(
                    "JLINKARM_IsHalted 返回 {halted}"
                )));
            }
            if started.elapsed() >= RECOVERY_TIMEOUT {
                return Err(target_recovery_error("目标未在两秒内暂停"));
            }
            thread::sleep(TARGET_POLL_INTERVAL);
        }
    }

    #[cfg(test)]
    fn write_test_word(&self, address: u32, value: u32) -> Result<(), JlinkError> {
        // SAFETY: the write is serialized and limited to Cortex-M debug PPB
        // registers by the test-only caller; the ABI was exercised in F0-A.
        let result = unsafe { (self.api.write_u32)(address, value) };
        if result < 0 {
            return Err(test_injection_error(format!(
                "JLINKARM_WriteU32(0x{address:08X}) 返回 {result}"
            )));
        }
        Ok(())
    }

    /// Halts the connected target and returns the resulting observed state.
    pub(crate) fn halt_and_observe(&mut self) -> Result<TargetState, JlinkError> {
        // SAFETY: the target connection is active and the call is serialized.
        let halt_status = unsafe { (self.api.halt)() };
        self.wait_until_halted().map_err(|error| {
            error.with_detail("dll_halt_status", serde_json::json!(halt_status))
        })?;
        self.observe_target_state()
    }

    /// Resumes a halted target and observes the stable final state.
    pub(crate) fn resume_and_observe(&mut self) -> Result<TargetState, JlinkError> {
        // SAFETY: the target connection is active and the call is serialized.
        unsafe { (self.api.go)() };
        self.wait_for_stable_state()
    }

    /// Resets and starts the target, then observes the stable final state.
    pub(crate) fn reset_run_and_observe(&mut self) -> Result<TargetState, JlinkError> {
        reset_dll_diagnostics();
        // SAFETY: the target connection is active and the reset call is serialized.
        let reset_status = unsafe { (self.api.reset)() };
        if reset_status < 0 {
            return Err(attach_dll_diagnostics(target_recovery_error(format!(
                "JLINKARM_Reset 返回 {reset_status}"
            ))));
        }
        // SAFETY: the successful reset left the uniquely owned target ready to run.
        unsafe { (self.api.go)() };
        self.wait_for_stable_state()
    }

    /// Resets and explicitly leaves the target halted.
    pub(crate) fn reset_halt_and_observe(&mut self) -> Result<TargetState, JlinkError> {
        reset_dll_diagnostics();
        // SAFETY: the target connection is active and the reset call is serialized.
        let reset_status = unsafe { (self.api.reset)() };
        if reset_status < 0 {
            return Err(attach_dll_diagnostics(target_recovery_error(format!(
                "JLINKARM_Reset 返回 {reset_status}"
            ))));
        }
        // SAFETY: the successful reset and halt are serialized through the gateway.
        let halt_status = unsafe { (self.api.halt)() };
        self.wait_until_halted().map_err(|error| {
            error
                .with_detail("dll_reset_status", serde_json::json!(reset_status))
                .with_detail("dll_halt_status", serde_json::json!(halt_status))
        })?;
        self.observe_target_state()
    }

    /// Executes exactly one instruction from an already halted target.
    pub(crate) fn step_and_observe(&mut self) -> Result<TargetState, JlinkError> {
        let before = self.observe_target_state()?;
        if before != TargetState::Halted {
            return Err(JlinkError::new(
                ErrorCode::InvalidStateTransition,
                "step 要求目标已经 halted；请先显式调用 halt",
                true,
            )
            .with_detail("expected", serde_json::json!("halted"))
            .with_detail("actual", serde_json::json!(before)));
        }
        // SAFETY: the target is confirmed halted and the no-argument ABI is
        // serialized by the unique gateway.
        let status = unsafe { (self.api.step)() };
        let after = self.observe_target_state()?;
        if status != 0 || after != TargetState::Halted {
            let cleanup = if after == TargetState::Halted {
                Ok(after)
            } else {
                self.halt_and_observe()
            };
            return Err(execution_uncertain_error(format!(
                "JLINKARM_Step 返回 {status}，step 后状态为 {after:?}，安全暂停结果为 {cleanup:?}"
            ))
            .with_detail("dll_status", serde_json::json!(status))
            .with_detail("observed_state", serde_json::json!(after)));
        }
        Ok(after)
    }

    fn wait_for_stable_state(&self) -> Result<TargetState, JlinkError> {
        let started = Instant::now();
        let mut running_since = None;
        let mut latest = TargetState::Unknown;
        while started.elapsed() < RECOVERY_TIMEOUT {
            latest = self.observe_target_state()?;
            match latest {
                TargetState::Running => {
                    let stable_since = running_since.get_or_insert_with(Instant::now);
                    if stable_since.elapsed() >= RUNNING_STABILITY_WINDOW {
                        return Ok(TargetState::Running);
                    }
                }
                TargetState::HardFault => return Ok(TargetState::HardFault),
                TargetState::Halted | TargetState::Unknown => running_since = None,
            }
            thread::sleep(TARGET_POLL_INTERVAL);
        }
        Ok(latest)
    }

    /// Captures all readable Cortex-M diagnostics after a recovery failure.
    pub(crate) fn fault_diagnostics(&self) -> FaultDiagnostics {
        let mut diagnostics = FaultDiagnostics {
            // SAFETY: register 15 is the Cortex-M program counter in the frozen ABI.
            pc: Some(unsafe { (self.api.read_reg)(15) }),
            ..FaultDiagnostics::default()
        };
        for (name, address, target) in [
            ("ipsr", ICSR, &mut diagnostics.ipsr),
            ("cfsr", CFSR, &mut diagnostics.cfsr),
            ("hfsr", HFSR, &mut diagnostics.hfsr),
            ("dfsr", DFSR, &mut diagnostics.dfsr),
        ] {
            match self.read_word(address) {
                Ok(value) => *target = Some(if name == "ipsr" { value & 0x1ff } else { value }),
                Err(_) => diagnostics.unavailable.push(name.to_owned()),
            }
        }
        diagnostics
    }

    /// Performs dynamic checks and reuses only explicitly supplied fingerprint-bound evidence.
    pub(crate) fn validation_report(
        &self,
        validation_runs: u64,
        reusable_checks: Option<&[ValidationCheck]>,
        running_background_access: Option<&ValidationCheck>,
    ) -> ValidationReport {
        let (spec, mode) = self
            .connected_spec
            .as_ref()
            .expect("validation requires an open target");
        let target_state_result = self.observe_target_state();
        let target_state = target_state_result
            .as_ref()
            .copied()
            .unwrap_or(TargetState::Unknown);
        let target_id = self.target_id;
        let mut checks = vec![
            reusable_check(reusable_checks, ValidationCheckKind::DllIdentity).unwrap_or_else(
                || {
                    // SAFETY: the DLL getter has no arguments and does not touch the target.
                    let dll_version = unsafe { (self.api.get_dll_version)() };
                    passed_check(
                        ValidationCheckKind::DllIdentity,
                        format!("已加载冻结 DLL，API 版本 {dll_version}"),
                    )
                },
            ),
            reusable_check(reusable_checks, ValidationCheckKind::RequiredExports).unwrap_or_else(
                || {
                    passed_check(
                        ValidationCheckKind::RequiredExports,
                        "2.5 所需导出已由唯一 gateway 解析",
                    )
                },
            ),
            reusable_check(reusable_checks, ValidationCheckKind::ProbeIdentity).unwrap_or_else(
                || {
                    let kind = ValidationCheckKind::ProbeIdentity;
                    match self.confirm_probe_serial(spec.probe_serial()) {
                        Ok(()) => passed_check(kind, format!("探针序列号 {}", spec.probe_serial())),
                        Err(error) => failed_check(
                            kind,
                            error.message,
                            "检查 probe.serial、USB 连接和探针占用状态",
                        ),
                    }
                },
            ),
            match target_state_result {
                Ok(_) => reusable_check(reusable_checks, ValidationCheckKind::TargetIdentity)
                    .unwrap_or_else(|| {
                        check(
                            ValidationCheckKind::TargetIdentity,
                            target_id.is_some_and(|value| value != 0),
                            format!(
                                "device={}，dll_device={}，target_id={target_id:?}",
                                spec.device(),
                                mode.dll_device(spec.device())
                            ),
                            "检查目标供电、器件型号和 SWD/JTAG 接线",
                        )
                    }),
                Err(error) => failed_check(
                    ValidationCheckKind::TargetIdentity,
                    error.to_string(),
                    "检查目标供电、器件型号、接口配置和调试链路",
                ),
            },
            reusable_check(reusable_checks, ValidationCheckKind::Interface).unwrap_or_else(|| {
                passed_check(
                    ValidationCheckKind::Interface,
                    format!("{:?} {} kHz", spec.interface(), spec.speed_khz()),
                )
            }),
        ];
        checks.push(self.background_access_check(target_state, running_background_access));
        checks.push(self.hss_validation_check(reusable_checks));
        ValidationReport {
            valid: checks.iter().all(|item| item.passed),
            checks,
            target_state,
            target_id,
            validation_runs,
            recovery_notifications: Vec::new(),
        }
    }

    fn background_access_check(
        &self,
        target_state: TargetState,
        running_background_access: Option<&ValidationCheck>,
    ) -> ValidationCheck {
        match target_state {
            TargetState::Running => match self.read_word(ICSR) {
                Ok(value) => passed_check(
                    ValidationCheckKind::BackgroundAccess,
                    format!("本次在 running 状态执行 ICSR 读取成功：0x{value:08X}"),
                ),
                Err(error) => failed_check(
                    ValidationCheckKind::BackgroundAccess,
                    error.to_string(),
                    "确认目标正在运行且支持后台内存访问",
                ),
            },
            TargetState::Halted | TargetState::HardFault => running_background_access
                .filter(|check| check.passed)
                .map_or_else(
                    || {
                        failed_check(
                            ValidationCheckKind::BackgroundAccess,
                            format!(
                                "目标当前为 {target_state:?}；没有同一连接中已成功的运行态后台访问证据"
                            ),
                            "先恢复 running 并执行 validate，再显式 halt",
                        )
                    },
                    |check| {
                        let mut reused = check.clone();
                        reused.evidence = ValidationCheckEvidence::Reused;
                        reused.detail = format!(
                            "目标当前为 {target_state:?}；复用同一连接中已成功的运行态证据：{}",
                            check.detail
                        );
                        reused
                    },
                ),
            TargetState::Unknown => failed_check(
                ValidationCheckKind::BackgroundAccess,
                "目标状态 unknown，不能执行或复用运行态后台访问检查",
                "重新建立可信目标连接后再验证",
            ),
        }
    }

    fn hss_validation_check(&self, reusable_checks: Option<&[ValidationCheck]>) -> ValidationCheck {
        if let Some(check) = reusable_check(reusable_checks, ValidationCheckKind::HssCapability) {
            return check;
        }
        match self.hss_capabilities() {
            Ok(caps) => passed_check(
                ValidationCheckKind::HssCapability,
                format!(
                    "max_blocks={}，max_frequency_hz={}，source_timestamp={} Hz/{} us，monotonic={}",
                    caps.max_blocks(),
                    caps.max_frequency_hz(),
                    caps.source_timestamp_frequency_hz(),
                    caps.source_timestamp_resolution_us(),
                    caps.source_timestamp_monotonic()
                ),
            ),
            Err(error) => failed_check(
                ValidationCheckKind::HssCapability,
                error.to_string(),
                "使用包含 GetCaps/Start/Read/Stop 的冻结 J-Link DLL；普通调试能力不受影响",
            ),
        }
    }

    fn read_word(&self, address: u32) -> Result<u32, JlinkError> {
        let mut value = 0_u32;
        let mut status = 0_u8;
        // SAFETY: both output pointers are valid for one 32-bit word.
        let count = unsafe { (self.api.read_mem_u32)(address, 1, &raw mut value, &raw mut status) };
        if count != 1 || status != 0 {
            return Err(target_connection_error(format!(
                "读取 0x{address:08X} 失败：count={count}，status={status}"
            )));
        }
        Ok(value)
    }

    fn exec_command(&self, command: &str) -> Result<(), JlinkError> {
        let command = CString::new(command).map_err(|_| {
            JlinkError::new(ErrorCode::ConfigInvalid, "J-Link 命令包含 NUL 字符", false)
        })?;
        let mut output = [0_i8; 512];
        let output_len = i32::try_from(output.len() - 1).expect("fixed output buffer fits i32");
        reset_dll_diagnostics();
        // SAFETY: pointers remain valid and one trailing zero byte is withheld so
        // the returned error output is always NUL-terminated for local parsing.
        let result =
            unsafe { (self.api.exec_command)(command.as_ptr(), output.as_mut_ptr(), output_len) };
        // SAFETY: the final byte remains zero even if the DLL fills its declared buffer.
        let output = unsafe { CStr::from_ptr(output.as_ptr()) }.to_string_lossy();
        let validation =
            validate_exec_command_result(command.to_string_lossy().as_ref(), result, &output);
        match validation {
            Ok(()) => {
                let _ = take_dll_diagnostics();
                Ok(())
            }
            Err(error) => Err(attach_dll_diagnostics(error)),
        }
    }
}

fn finish_download_after_segments(
    write_result: Result<(), JlinkError>,
    facts: &mut ProgramExecutionFacts,
    next_stage: ProgramStage,
    operation: &str,
    end_download: impl FnOnce() -> i32,
) -> Result<(), JlinkError> {
    if let Err(error) = write_result {
        // A failed segment must short-circuit immediately. Calling EndDownload
        // here could finalize earlier buffered writes and would be a new side effect.
        return Err(attach_dll_diagnostics(error));
    }
    facts.advance(ProgramStage::SegmentCommit, ProgramStage::EndDownload);
    let value = end_download();
    if value < 0 {
        return Err(attach_dll_diagnostics(
            JlinkError::new(
                ErrorCode::ExecutionUncertain,
                format!("{operation} returned {value}"),
                false,
            )
            .with_detail("dll_return_code", json!(value)),
        ));
    }
    let _ = take_dll_diagnostics();
    facts.confirm_submitted();
    facts.advance(ProgramStage::EndDownload, next_stage);
    Ok(())
}

impl Drop for DllGateway {
    fn drop(&mut self) {
        self.close_target();
        if self.quarantined {
            // Do not call Close/Stop or run DLL unload callbacks on this thread.
            // The process owns the remaining module until it terminates.
            // An unconfirmed Stop may still reference the descriptors.
            std::mem::forget(self.hss_blocks.take());
            return;
        }
        if !self.module.is_null() {
            log_native_boundary("target", "native_call=FreeLibrary boundary=enter");
            // SAFETY: `module` was returned by LoadLibraryExW and is freed exactly once here.
            let result = unsafe { FreeLibrary(self.module) };
            log_native_boundary(
                "target",
                &format!("native_call=FreeLibrary boundary=return result={result}"),
            );
        }
    }
}

/// Classifies one halt observation without reading Cortex-M PPB state while running.
///
/// J-Link 6.98a may reject ICSR reads from a running S32K144. A caught
/// `HardFault` is distinguished only after the DLL reports the core halted.
fn classify_observed_target_state(
    halted: bool,
    read_icsr: impl FnOnce() -> Result<u32, JlinkError>,
) -> Result<TargetState, JlinkError> {
    if !halted {
        return Ok(TargetState::Running);
    }
    if read_icsr()? & 0x1ff == 3 {
        Ok(TargetState::HardFault)
    } else {
        Ok(TargetState::Halted)
    }
}

fn classify_register_read_failure(
    register: CoreRegister,
    dll_status: u8,
    target_state: TargetState,
) -> JlinkError {
    let (code, message) = if target_state == TargetState::Running {
        (
            ErrorCode::InvalidStateTransition,
            format!(
                "目标运行时不能读取核心寄存器 {}；请先显式 halt",
                register.canonical_name()
            ),
        )
    } else {
        (
            ErrorCode::TargetConnectFailed,
            format!(
                "目标处于 {target_state:?} 时读取核心寄存器 {} 失败",
                register.canonical_name()
            ),
        )
    };
    let mut error = JlinkError::new(code, message, true)
        .with_detail("register", serde_json::json!(register.canonical_name()))
        .with_detail("dll_status", serde_json::json!(dll_status))
        .with_detail("target_state", serde_json::json!(target_state));
    if target_state == TargetState::Running {
        error = error.with_detail(
            "recommendation",
            serde_json::json!("先调用 jlink_control.halt，再读取核心寄存器"),
        );
    }
    error
}

fn hss_start_error(status: i32) -> JlinkError {
    JlinkError::new(
        ErrorCode::HssStartFailed,
        format!("JLINK_HSS_Start 返回失败状态 {status}，再次采集前需显式断开并重新连接"),
        true,
    )
    .with_detail("dll_return_code", json!(status))
}

fn validate_probe_serial(expected: u32, result: i32) -> Result<(), JlinkError> {
    let actual = u32::try_from(result).map_err(|_| {
        target_connection_error(format!("JLINKARM_GetSN 返回 {result}，无法确认探针身份"))
            .with_detail("dll_return_code", json!(result))
            .with_detail("expected_serial", json!(expected))
    })?;
    if actual != expected {
        return Err(target_connection_error(format!(
            "探针身份不匹配：期望 {expected}，实际 {actual}"
        )));
    }
    Ok(())
}

fn connect_error(status: i32) -> JlinkError {
    let error = target_connection_error(format!("JLINKARM_Connect 返回 {status}"))
        .with_detail("dll_return_code", json!(status));
    if status == -257 {
        error.with_detail("dll_error_name", json!("JLINK_ERR_EMU_COMM_ERROR"))
    } else {
        error
    }
}

fn probe_max_block(query: Option<GetMaxMemBlockFn>) -> Option<u32> {
    let query = query?;
    // SAFETY: optional 6.98a x64 getter, no arguments, serialized on the DLL
    // thread between OpenEx and Close. Zero also means unsupported/short reply.
    let bytes = unsafe { query() };
    (bytes != 0).then_some(bytes)
}

fn diagnose_connect_memory(mut error: JlinkError, query: Option<GetMaxMemBlockFn>) -> JlinkError {
    let Some(details) = &error.details else {
        return error;
    };
    if details.get("dll_return_code") == Some(&json!(-262))
        && details
            .get("dll_diagnostics")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| text.contains("low on memory"))
    {
        // Preserve the original error. This is a separate observation, not
        // necessarily the value used inside Connect. Never retry Connect.
        error = error.with_detail("probe_low_memory_reported", json!(true));
        if let Some(bytes) = probe_max_block(query) {
            error = error.with_detail("probe_max_block_recheck_bytes", json!(bytes));
        }
    }
    error
}

/// Requires the reset-halt preparation established for the frozen Flash algorithm.
fn require_flash_reset_halted(state: TargetState) -> Result<(), JlinkError> {
    if state == TargetState::Halted {
        Ok(())
    } else {
        Err(target_recovery_error(format!(
            "Flash 操作前未能确认目标 halted：实际={state:?}"
        )))
    }
}

fn reusable_check(
    checks: Option<&[ValidationCheck]>,
    kind: ValidationCheckKind,
) -> Option<ValidationCheck> {
    checks?
        .iter()
        .find(|check| check.kind == kind)
        .map(|check| {
            let mut reused = check.clone();
            reused.evidence = ValidationCheckEvidence::Reused;
            reused
        })
}

fn passed_check(kind: ValidationCheckKind, detail: impl Into<String>) -> ValidationCheck {
    ValidationCheck {
        kind,
        passed: true,
        evidence: ValidationCheckEvidence::Executed,
        detail: detail.into(),
        recommendation: None,
    }
}

fn failed_check(
    kind: ValidationCheckKind,
    detail: impl Into<String>,
    recommendation: impl Into<String>,
) -> ValidationCheck {
    ValidationCheck {
        kind,
        passed: false,
        evidence: ValidationCheckEvidence::Executed,
        detail: detail.into(),
        recommendation: Some(recommendation.into()),
    }
}

fn check(
    kind: ValidationCheckKind,
    passed: bool,
    detail: impl Into<String>,
    recommendation: impl Into<String>,
) -> ValidationCheck {
    if passed {
        passed_check(kind, detail)
    } else {
        failed_check(kind, detail, recommendation)
    }
}

/// Interprets the frozen 6.98a byte-oriented memory-read status.
///
/// `JLINKARM_ReadMem` returns zero only after its internal transfer completed
/// the requested byte count. Unlike the typed memory-read exports, its return
/// value is a status and must not be compared with the requested length.
fn validate_read_mem_result(address: u32, length: usize, result: i32) -> Result<(), JlinkError> {
    if result == 0 {
        return Ok(());
    }
    Err(target_connection_error(format!(
        "JLINKARM_ReadMem(0x{address:08X}, {length}) 返回错误状态 {result}"
    ))
    .with_detail("address", serde_json::json!(format!("0x{address:08X}")))
    .with_detail("requested_length", serde_json::json!(length))
    .with_detail("dll_status", serde_json::json!(result)))
}

fn target_connection_error(message: impl Into<String>) -> JlinkError {
    JlinkError::new(ErrorCode::TargetConnectFailed, message, true)
}

fn validate_exec_command_result(
    command: &str,
    result: i32,
    error_output: &str,
) -> Result<(), JlinkError> {
    let error_output = error_output.trim();
    if result >= 0 && error_output.is_empty() {
        return Ok(());
    }
    let mut error =
        target_connection_error(format!("JLINKARM_ExecCommand({command}) 返回 {result}"));
    if !error_output.is_empty() {
        error = error.with_detail("dll_error_output", serde_json::json!(error_output));
    }
    Err(error)
}

fn target_recovery_error(message: impl Into<String>) -> JlinkError {
    JlinkError::new(ErrorCode::TargetRecoveryFailed, message, false)
}

fn execution_uncertain_error(message: impl Into<String>) -> JlinkError {
    JlinkError::new(ErrorCode::ExecutionUncertain, message, false)
}

#[cfg(test)]
fn test_injection_error(message: impl Into<String>) -> JlinkError {
    JlinkError::new(ErrorCode::TargetRecoveryFailed, message, false)
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, env, ffi::c_void, mem, path::PathBuf};

    use jlink_domain::{
        CoreRegister, ErrorCode, FlashRegion, JlinkError, MemoryRange, MemoryRegionKind,
        ProgramExecutionFacts, ProgramStage, TargetConnectionSpec, TargetInterface, TargetState,
        ValidationCheckEvidence, ValidationCheckKind,
    };

    use super::{
        DLL_DIAGNOSTIC_BYTES, DeviceInfo, DllDiagnosticBuffer, DllGateway, HssApi, HssBlock,
        HssCaps, classify_observed_target_state, classify_register_read_failure,
        finish_download_after_segments, hss_start_error, passed_check, require_flash_reset_halted,
        reusable_check, validate_exec_command_result, validate_read_mem_result,
    };

    unsafe extern "C" fn hss_get_caps_stub(_caps: *mut HssCaps) -> i32 {
        0
    }

    unsafe extern "C" fn hss_start_stub(
        _blocks: *mut HssBlock,
        _block_count: i32,
        _period_us: i32,
        _flags: i32,
    ) -> i32 {
        0
    }

    unsafe extern "C" fn hss_read_stub(_buffer: *mut c_void, _buffer_bytes: u32) -> i32 {
        0
    }

    unsafe extern "C" fn hss_stop_stub() -> i32 {
        0
    }

    #[test]
    fn frozen_x64_device_info_prefix_is_568_bytes() {
        assert_eq!(std::mem::size_of::<DeviceInfo>(), 568);
    }

    #[test]
    fn hss_start_failure_is_retryable_by_public_contract() {
        let error = hss_start_error(-2);
        assert!(error.message.contains("-2"));
        assert_eq!(error.code, ErrorCode::HssStartFailed);
        assert!(error.retryable);
        assert_eq!(error.details.unwrap()["dll_return_code"], -2);
    }

    #[test]
    #[ignore = "requires a selected DLL for export resolution only; GetSN is stubbed"]
    fn get_sn_failure_keeps_connect_context_and_never_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn failed_serial() -> i32 {
            CALLS.fetch_add(1, Ordering::Relaxed);
            super::capture_dll_diagnostic(b"error: ", c"serial unavailable".as_ptr());
            -3
        }
        let path = PathBuf::from(env::var("JLINK_MCP_T_P3_ABI_DLL").unwrap());
        let mut gateway = DllGateway::load(&path).unwrap();
        gateway.api.get_serial = failed_serial;
        super::reset_dll_diagnostics();
        super::capture_dll_diagnostic(b"log: ", c"connection context".as_ptr());
        let error = gateway.confirm_probe_serial(260_106_173).unwrap_err();
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
        let details = error.details.unwrap();
        assert_eq!(details["dll_return_code"], -3);
        assert_eq!(
            details["dll_diagnostics"],
            "log: connection context\nerror: serial unavailable"
        );
        assert!(super::take_dll_diagnostics().is_none());
        assert!(!gateway.opened);
    }

    #[test]
    fn signed_get_sn_failure_never_becomes_a_probe_identity() {
        for expected in [260_106_173, 4_294_967_293] {
            let error = super::validate_probe_serial(expected, -3).unwrap_err();
            assert_eq!(error.code, ErrorCode::TargetConnectFailed);
            assert_eq!(error.details.unwrap()["dll_return_code"], -3);
            assert!(error.message.contains("GetSN"));
        }
        super::validate_probe_serial(260_106_173, 260_106_173).unwrap();
        let mismatch = super::validate_probe_serial(260_106_173, 123).unwrap_err();
        assert!(mismatch.message.contains("实际 123"));
    }

    #[test]
    fn connect_memory_recheck_is_scoped_and_preserves_original_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn query() -> u32 {
            CALLS.fetch_add(1, Ordering::Relaxed);
            408
        }
        unsafe extern "C" fn unsupported() -> u32 {
            0
        }
        let low = |code| {
            super::connect_error(code).with_detail(
                "dll_diagnostics",
                serde_json::json!("The connected J-Link is low on memory."),
            )
        };
        for error in [super::connect_error(-262), low(-257)] {
            let result = super::diagnose_connect_memory(error.clone(), Some(query));
            assert_eq!(result.details, error.details);
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), 0);
        for getter in [None, Some(unsupported as super::GetMaxMemBlockFn)] {
            let details = super::diagnose_connect_memory(low(-262), getter)
                .details
                .unwrap();
            assert_eq!(details["probe_low_memory_reported"], true);
            assert!(!details.contains_key("probe_max_block_recheck_bytes"));
        }
        let original = low(-262);
        let result = super::diagnose_connect_memory(original.clone(), Some(query));
        assert_eq!(result.code, original.code);
        assert_eq!(result.retryable, original.retryable);
        assert_eq!(result.message, original.message);
        let details = result.details.unwrap();
        assert_eq!(details["dll_return_code"], -262);
        assert_eq!(
            details["dll_diagnostics"],
            original.details.unwrap()["dll_diagnostics"]
        );
        assert_eq!(details["probe_max_block_recheck_bytes"], 408);
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn connect_failure_preserves_transport_code_without_guessing_unknown_codes() {
        let error = super::connect_error(-257);
        assert_eq!(error.code, ErrorCode::TargetConnectFailed);
        let details = error.details.unwrap();
        assert_eq!(details["dll_return_code"], -257);
        assert_eq!(details["dll_error_name"], "JLINK_ERR_EMU_COMM_ERROR");
        assert!(
            !super::connect_error(-2)
                .details
                .unwrap()
                .contains_key("dll_error_name")
        );
    }

    #[test]
    fn t_p3_abi_matches_frozen_hss_structures_and_function_signatures() {
        assert_eq!(mem::size_of::<HssBlock>(), 16);
        assert_eq!(mem::align_of::<HssBlock>(), 4);
        assert_eq!(mem::offset_of!(HssBlock, address), 0);
        assert_eq!(mem::offset_of!(HssBlock, byte_count), 4);
        assert_eq!(mem::offset_of!(HssBlock, flags), 8);
        assert_eq!(mem::offset_of!(HssBlock, reserved), 12);

        assert_eq!(mem::size_of::<HssCaps>(), 32);
        assert_eq!(mem::align_of::<HssCaps>(), 4);
        assert_eq!(mem::offset_of!(HssCaps, max_blocks), 0);
        assert_eq!(mem::offset_of!(HssCaps, max_frequency_hz), 4);
        assert_eq!(mem::offset_of!(HssCaps, flags), 8);
        assert_eq!(mem::offset_of!(HssCaps, reserved), 12);

        let api = HssApi {
            get_caps: Some(hss_get_caps_stub),
            start: Some(hss_start_stub),
            read: Some(hss_read_stub),
            stop: Some(hss_stop_stub),
        };
        assert!(api.missing_exports().is_empty());
    }

    #[test]
    fn t_p3_abi_reports_only_missing_hss_exports() {
        let api = HssApi {
            get_caps: Some(hss_get_caps_stub),
            start: None,
            read: None,
            stop: Some(hss_stop_stub),
        };
        assert_eq!(api.missing_exports(), ["JLINK_HSS_Start", "JLINK_HSS_Read"]);
    }

    #[test]
    fn exec_command_requires_empty_error_output() {
        validate_exec_command_result("device = S32K144", 0, "")
            .expect("empty error output is accepted");

        let rejected =
            validate_exec_command_result("device = MissingDevice", 0, "Unknown device selected.")
                .expect_err("DLL error output must reject the command");
        assert_eq!(rejected.code, ErrorCode::TargetConnectFailed);
        assert_eq!(
            rejected
                .details
                .as_ref()
                .and_then(|details| details.get("dll_error_output")),
            Some(&serde_json::json!("Unknown device selected."))
        );

        let failed = validate_exec_command_result("device = S32K144", -1, "")
            .expect_err("negative return code must reject the command");
        assert_eq!(failed.code, ErrorCode::TargetConnectFailed);
    }

    #[test]
    fn running_observation_skips_icsr_but_halted_hardfault_reads_it() {
        let read_attempted = Cell::new(false);
        let running = classify_observed_target_state(false, || {
            read_attempted.set(true);
            Ok(3)
        })
        .expect("running state does not require ICSR");
        assert_eq!(running, TargetState::Running);
        assert!(!read_attempted.get());

        let hardfault = classify_observed_target_state(true, || Ok(3))
            .expect("halted HardFault is classified from ICSR");
        assert_eq!(hardfault, TargetState::HardFault);
    }

    #[test]
    fn register_item_failure_distinguishes_running_from_halted_access() {
        let running = classify_register_read_failure(CoreRegister::Pc, 255, TargetState::Running);
        assert_eq!(running.code, ErrorCode::InvalidStateTransition);
        assert!(running.retryable);
        let running_details = running.details.expect("running details");
        assert_eq!(
            running_details["target_state"],
            serde_json::json!("running")
        );

        let halted = classify_register_read_failure(CoreRegister::Pc, 255, TargetState::Halted);
        assert_eq!(halted.code, ErrorCode::TargetConnectFailed);
        assert!(halted.retryable);
        let halted_details = halted.details.expect("halted details");
        assert_eq!(halted_details["target_state"], serde_json::json!("halted"));
    }

    #[test]
    fn validation_check_provenance_changes_only_when_evidence_is_reused() {
        let executed = passed_check(ValidationCheckKind::DllIdentity, "frozen DLL");
        assert_eq!(executed.evidence, ValidationCheckEvidence::Executed);

        let reused = reusable_check(Some(std::slice::from_ref(&executed)), executed.kind)
            .expect("same-fingerprint evidence");
        assert_eq!(reused.evidence, ValidationCheckEvidence::Reused);
        assert_eq!(reused.detail, executed.detail);
    }

    #[test]
    fn flash_operation_requires_confirmed_reset_halted_state() {
        require_flash_reset_halted(TargetState::Halted)
            .expect("reset-halted target is ready for Flash");
        for state in [
            TargetState::Running,
            TargetState::HardFault,
            TargetState::Unknown,
        ] {
            let error =
                require_flash_reset_halted(state).expect_err("non-halted state is rejected");
            assert_eq!(error.code, ErrorCode::TargetRecoveryFailed);
        }
    }

    #[test]
    fn segment_failure_never_dispatches_end_download() {
        let mut facts = ProgramExecutionFacts::new();
        facts.advance(
            ProgramStage::TargetPreparation,
            ProgramStage::LoaderRamPreflight,
        );
        facts.advance(
            ProgramStage::LoaderRamPreflight,
            ProgramStage::BeginDownload,
        );
        facts.dispatch_side_effect();
        facts.advance(ProgramStage::BeginDownload, ProgramStage::SegmentCommit);
        facts.submit(0, 16);
        let end_called = Cell::new(false);
        let write_error =
            JlinkError::new(ErrorCode::ExecutionUncertain, "segment write failed", false);

        let error = finish_download_after_segments(
            Err(write_error),
            &mut facts,
            ProgramStage::VerifyPreparation,
            "JLINKARM_EndDownload",
            || {
                end_called.set(true);
                0
            },
        )
        .expect_err("segment failure must short-circuit");

        assert_eq!(error.code, ErrorCode::ExecutionUncertain);
        assert!(!end_called.get());
        assert_eq!(facts.current_stage, ProgramStage::SegmentCommit);
        assert!(facts.confirmed_ranges.is_empty());
    }

    #[test]
    fn generic_read_mem_uses_zero_success_status() {
        validate_read_mem_result(0, 784, 0).expect("zero is the frozen success status");

        let error =
            validate_read_mem_result(0, 784, 1).expect_err("non-zero status must reject the read");
        assert_eq!(error.code, ErrorCode::TargetConnectFailed);
        let details = error.details.expect("read failure details");
        assert_eq!(
            details.get("requested_length"),
            Some(&serde_json::json!(784))
        );
        assert_eq!(details.get("dll_status"), Some(&serde_json::json!(1)));
        assert!(!details.contains_key("actual_length"));
    }

    mod attach_fixture {
        use super::{
            DllGateway, ErrorCode, PathBuf, ProgramExecutionFacts, TargetConnectionSpec,
            TargetInterface, env,
        };
        use std::ffi::{CStr, c_char};
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};

        static HALTED: AtomicBool = AtomicBool::new(false);
        static ID: AtomicU32 = AtomicU32::new(42);
        static TRACE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        unsafe extern "C" fn open(
            _: Option<crate::gateway::DllLogFn>,
            _: Option<crate::gateway::DllLogFn>,
        ) -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "C" fn close() {
            TRACE.lock().unwrap().push("close".into());
        }
        unsafe extern "C" fn command(cmd: *const c_char, _: *mut c_char, _: i32) -> i32 {
            // SAFETY: exec_command supplies a live CString for this call.
            let text = unsafe { CStr::from_ptr(cmd) }.to_string_lossy();
            if text.starts_with("device = ") {
                TRACE.lock().unwrap().push(text.into_owned());
            }
            0
        }
        unsafe extern "C" fn connect() -> i32 {
            TRACE.lock().unwrap().push("connect".into());
            0
        }
        unsafe extern "C" fn halt() -> i8 {
            TRACE.lock().unwrap().push("halt".into());
            HALTED.store(true, SeqCst);
            0
        }
        unsafe extern "C" fn is_halted() -> i8 {
            i8::from(HALTED.load(SeqCst))
        }
        unsafe extern "C" fn connected() -> i8 {
            1
        }
        unsafe extern "C" fn id() -> u32 {
            ID.load(SeqCst)
        }
        unsafe extern "C" fn serial() -> i32 {
            123
        }
        unsafe extern "C" fn probe(_: u32) -> i32 {
            0
        }
        unsafe extern "C" fn interface(_: i32) -> i32 {
            0
        }
        unsafe extern "C" fn speed(_: i32) {}
        unsafe extern "C" fn read(_: u32, _: u32, _: *mut u32, _: *mut u8) -> i32 {
            1
        }

        fn stub_gateway() -> DllGateway {
            let path = PathBuf::from(env::var("JLINK_MCP_T_P3_ABI_DLL").unwrap());
            let mut gateway = DllGateway::load(&path).unwrap();
            let api = &mut gateway.api;
            api.open_ex = open;
            api.close = close;
            api.exec_command = command;
            api.connect = connect;
            api.get_max_mem_block = None;
            api.halt = halt;
            api.is_halted = is_halted;
            api.is_connected = connected;
            api.get_target_id = id;
            api.get_serial = serial;
            api.select_probe = probe;
            api.select_tif = interface;
            api.set_speed = speed;
            api.read_mem_u32 = read;
            gateway
        }

        fn bind_stm32_project(gateway: &mut DllGateway) {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join(".jlink-mcp");
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(
                dir.join("device-adapter.toml"),
                r#"
                        [device]
                        name = "STM32F103C8"
                        running_attach = "generic_core"
                        core = "Cortex-M3"
                    "#,
            )
            .unwrap();
            gateway.bind_project(&dir.join("captures"));
            let other =
                TargetConnectionSpec::new("S32K144", TargetInterface::Swd, 1000, Some(123), None)
                    .unwrap();
            TRACE.lock().unwrap().clear();
            assert!(
                matches!(gateway.open_target(&other), Err(e) if e.code == ErrorCode::ConfigInvalid)
            );
            assert!(TRACE.lock().unwrap().is_empty());
        }

        #[test]
        #[ignore = "requires 6.98a device database only; probe and target functions are stubbed"]
        fn z20k146m_program_handoff_is_single_and_requires_halted_identity() {
            let mut gateway = stub_gateway();
            gateway.adapters = super::super::Adapters::builtin().unwrap();
            gateway
                .adapters
                .extend(
                    r#"
                [[device]]
                name = "S32K144"
                running_attach = "generic_core"
                core = "Cortex-M4"
            "#,
                )
                .unwrap();
            let wrong = TargetConnectionSpec::new(
                "STM32F103C8",
                TargetInterface::Swd,
                1000,
                Some(123),
                None,
            )
            .unwrap();
            TRACE.lock().unwrap().clear();
            let Err(mismatch) = gateway.open_with_mode(
                &wrong,
                super::super::ConnectionMode::RunningAttach("Cortex-M4"),
            ) else {
                panic!("mismatched core accepted")
            };
            assert_eq!(mismatch.code, ErrorCode::ConfigInvalid);
            assert!(TRACE.lock().unwrap().is_empty());
            for (device, core) in [
                ("Z20K146M", "Cortex-M4"),
                ("S32K144", "Cortex-M4"),
                ("STM32F103C8", "Cortex-M3"),
            ] {
                if device == "STM32F103C8" {
                    bind_stm32_project(&mut gateway);
                }
                let attached = format!("device = {core}");
                let spec =
                    TargetConnectionSpec::new(device, TargetInterface::Swd, 1000, Some(123), None)
                        .unwrap();
                let selected = format!("device = {device}");
                for changed in [false, true] {
                    ID.store(42, SeqCst);
                    HALTED.store(false, SeqCst);
                    TRACE.lock().unwrap().clear();
                    gateway.open_target(&spec).unwrap();
                    let mut facts = ProgramExecutionFacts::new();
                    assert!(gateway.prepare_flash_operation(&mut facts).is_err());
                    assert!(!facts.side_effect_dispatched);
                    if changed {
                        ID.store(43, SeqCst);
                    }
                    let result = gateway.select_program_device(&spec, &mut facts);
                    assert!(facts.side_effect_dispatched);
                    if changed {
                        assert_eq!(result.unwrap_err().code, ErrorCode::TargetConnectFailed);
                    } else {
                        assert!(result.unwrap());
                        assert!(!gateway.select_program_device(&spec, &mut facts).unwrap());
                    }
                    gateway.close_target();
                    assert_eq!(
                        *TRACE.lock().unwrap(),
                        [
                            attached.as_str(),
                            "connect",
                            "halt",
                            "close",
                            selected.as_str(),
                            "connect",
                            "close"
                        ]
                    );
                }
            }
        }
    }
    #[test]
    fn z20k146m_uses_core_only_for_running_attach() {
        use super::ConnectionMode::Device;
        let adapters = super::Adapters::builtin().unwrap();
        let running = super::ConnectionMode::RunningAttach("Cortex-M4");
        for name in ["Z20K146M", " z20k146m "] {
            assert_eq!(adapters.mode(name).unwrap(), running);
            assert_eq!(running.dll_device(name), "Cortex-M4");
            assert_eq!(Device.dll_device(name), name);
        }
        for name in ["Z20K146MC", "Z20K118N", "S32K144"] {
            assert_eq!(adapters.mode(name).unwrap(), Device);
        }
        running
            .check_attach(false, false, TargetState::Running)
            .unwrap();
        for state in [
            TargetState::Halted,
            TargetState::HardFault,
            TargetState::Unknown,
        ] {
            assert!(
                !running
                    .check_attach(false, false, state)
                    .unwrap_err()
                    .retryable
            );
        }
        for markers in [(true, false), (false, true), (true, true)] {
            assert!(
                running
                    .check_attach(markers.0, markers.1, TargetState::Running)
                    .is_err()
            );
        }
        Device
            .check_attach(true, true, TargetState::Halted)
            .unwrap();
    }

    #[test]
    fn script_reports_survive_text_truncation_but_not_a_new_connection() {
        let mut log = DllDiagnosticBuffer::new();
        log.append(b"log: ", &[b'x'; DLL_DIAGNOSTIC_BYTES]);
        log.append(b"log: ", b"Init SRAM Begin\r\n");
        assert!(log.sram_init_begin && !log.sram_init_end);
        log.append(b"log: ", b"Init SRAM End");
        assert!(log.sram_init_end);
        assert!(log.take().unwrap().ends_with("[diagnostics truncated]"));
        assert!(!log.sram_init_begin && !log.sram_init_end);
    }

    #[test]
    fn dll_diagnostics_are_bounded_and_cleared_after_take() {
        let mut diagnostics = DllDiagnosticBuffer::new();
        diagnostics.append(b"error: ", &vec![b'x'; DLL_DIAGNOSTIC_BYTES * 2]);
        assert_eq!(diagnostics.len, DLL_DIAGNOSTIC_BYTES);
        assert!(diagnostics.truncated);

        let output = diagnostics.take().expect("bounded diagnostic output");
        assert!(output.ends_with("[diagnostics truncated]"));
        assert_eq!(diagnostics.len, 0);
        assert!(!diagnostics.truncated);
    }

    #[test]
    #[ignore = "requires the explicitly fingerprinted J-Link 6.98a DLL"]
    fn t_p3_abi_frozen_dll_has_required_hss_exports() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static QUERIES: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn memory() -> u32 {
            QUERIES.fetch_add(1, Ordering::Relaxed);
            408
        }
        unsafe extern "C" fn zero_with_data(buffer: *mut c_void, _: u32) -> i32 {
            // SAFETY: test supplies a buffer of at least eight bytes.
            unsafe { buffer.cast::<u8>().add(7).write(42) };
            0
        }
        unsafe extern "C" fn multiple_records(buffer: *mut c_void, size: u32) -> i32 {
            if size < 16 {
                return -1;
            }
            // SAFETY: size was checked above.
            unsafe { buffer.cast::<u8>().write_bytes(17, 16) };
            16
        }
        unsafe extern "C" fn too_many_bytes(_: *mut c_void, _: u32) -> i32 {
            65_537
        }
        unsafe extern "C" fn failed_stop() -> i32 {
            -1
        }
        let path = PathBuf::from(
            env::var("JLINK_MCP_T_P3_ABI_DLL")
                .expect("JLINK_MCP_T_P3_ABI_DLL must name the frozen DLL"),
        );
        let mut gateway = DllGateway::load(&path).expect("load frozen DLL");
        assert!(gateway.api.hss.missing_exports().is_empty());
        assert!(gateway.api.get_max_mem_block.replace(memory).is_some());
        // Replace native functions before exercising the ownership guards.
        gateway.api.hss.read = Some(hss_read_stub);
        gateway.api.hss.stop = Some(hss_stop_stub);
        let mut buffer = vec![9; 65_536];
        gateway.hss_blocks = Some(vec![HssBlock::default()]);
        assert_eq!(gateway.read_hss(&mut buffer, 8).unwrap(), 0);
        assert!(buffer[8..].iter().all(|b| *b == 9));
        gateway.api.hss.read = Some(zero_with_data);
        assert_eq!(gateway.read_hss(&mut buffer, 8).unwrap(), 8);
        assert_eq!(buffer[7], 42);
        gateway.api.hss.read = Some(multiple_records);
        assert_eq!(gateway.read_hss(&mut buffer, 8).unwrap(), 16);
        assert_eq!(&buffer[..16], &[17; 16]);
        gateway.api.hss.read = Some(hss_read_stub);
        assert_eq!(gateway.read_hss(&mut buffer, 8).unwrap(), 0);
        assert_eq!(&buffer[8..16], &[17; 8]);
        gateway.api.hss.read = Some(too_many_bytes);
        assert_eq!(
            gateway.read_hss(&mut buffer, 8).unwrap_err().code,
            ErrorCode::FrameInvalid
        );
        gateway.stop_hss().unwrap();
        assert_eq!(
            gateway.read_hss(&mut buffer, 8).unwrap_err().code,
            ErrorCode::InvalidStateTransition
        );
        assert_eq!(
            gateway.stop_hss().unwrap_err().code,
            ErrorCode::InvalidStateTransition
        );
        gateway.hss_blocks = Some(vec![HssBlock::default()]);
        gateway.api.hss.stop = Some(failed_stop);
        assert_eq!(
            gateway.stop_hss().unwrap_err().code,
            ErrorCode::TargetRecoveryFailed
        );
        assert!(gateway.is_quarantined());
        let tracing = env::var("JLINK_MCP_TRACE_PROBE_MEMORY").as_deref() == Ok("1");
        assert_eq!(QUERIES.load(Ordering::Relaxed), usize::from(tracing));
        assert_eq!(
            gateway.read_hss(&mut buffer, 8).unwrap_err().code,
            ErrorCode::InvalidStateTransition
        );
        assert_eq!(
            gateway.stop_hss().unwrap_err().code,
            ErrorCode::InvalidStateTransition
        );
    }

    #[test]
    #[ignore = "requires an explicitly selected DLL; does not open a probe"]
    fn unknown_device_is_rejected_before_probe_open() {
        let path = PathBuf::from(env::var("JLINK_MCP_DEVICE_CHECK_DLL").expect("selected DLL"));
        let mut gateway = DllGateway::load(&path).expect("load DLL");
        let spec = TargetConnectionSpec::new(
            "JLINK_MCP_NONEXISTENT_DEVICE_20260907",
            TargetInterface::Swd,
            1_000,
            Some(1),
            None,
        )
        .expect("valid request syntax");
        let error = gateway
            .open_target(&spec)
            .err()
            .expect("unknown device must fail offline");
        assert_eq!(error.code, ErrorCode::ConfigInvalid);
        assert!(!error.retryable);
        assert!(!gateway.opened);
        let details = error.details.expect("actionable device diagnostic");
        assert_eq!(details["device"], spec.device());
        assert_eq!(details["dll_path"], serde_json::json!(path));
    }

    #[test]
    fn raw_hss_reports_effective_banks_and_does_not_expand_mismatched_ram() {
        let adapters = super::Adapters::builtin().unwrap();
        let mut info = super::DeviceInfo::default();
        info.flash_areas[0].size = 0x0010_0000;
        info.ram_areas[0] = super::DeviceArea {
            address: 0x2000_0000,
            size: 0x4000,
        };
        let phase = MemoryRange::raw(0x2000_60e8, 1).unwrap();
        DllGateway::check_hss_ram(&adapters, "Z20K146M", info, &[phase]).unwrap();
        for (name, size, address, policy, effective) in [
            ("Other", 0x4000, 0x2000_60e8, "database", 0x4000),
            (
                "Z20K146M",
                0x2000,
                0x2000_60e8,
                "native_ram_mismatch",
                0x2000,
            ),
            (
                "Z20K146M",
                0x4000,
                0x2002_0000,
                "adapter_applied",
                0x0002_0000,
            ),
        ] {
            info.ram_areas[0].size = size;
            let range = MemoryRange::raw(address, 1).unwrap();
            let error = DllGateway::check_hss_ram(&adapters, name, info, &[range]).unwrap_err();
            assert_eq!(error.code, ErrorCode::AddressOutOfRange);
            let details = error.details.unwrap();
            assert_eq!(details["hss_ram_policy"], policy);
            assert_eq!(details["hss_ram_banks"][0]["length"], effective);
            assert_eq!(details["device"], name);
        }
    }

    #[test]
    fn hss_workram_exception_is_exact_and_bounded() {
        let mut info = super::DeviceInfo::default();
        info.flash_areas[0].size = 0x0010_0000;
        info.ram_areas[0] = super::DeviceArea {
            address: 0x2000_0000,
            size: 0x4000,
        };
        let adapters = super::Adapters::builtin().unwrap();
        adapters.adjust_hss_read_ram("Z20K146MC", &mut info);
        assert_eq!(info.ram_areas[0].size, 0x4000);
        let mut other = info;
        other.ram_areas[1].size = 1;
        adapters.adjust_hss_read_ram("Z20K146M", &mut other);
        assert_eq!(other.ram_areas[0].size, 0x4000);
        adapters.adjust_hss_read_ram("Z20K146M", &mut info);
        let map = DllGateway::memory_map_from_info(&info).unwrap();
        let classify = |addr, len| map.classify(MemoryRange::new(addr, len).unwrap());
        assert_eq!(classify(0x2000_60e8, 1).unwrap(), MemoryRegionKind::Ram);
        assert_eq!(classify(0x2001_ffff, 1).unwrap(), MemoryRegionKind::Ram);
        assert!(classify(0x2001_ffff, 2).is_err());
        assert_eq!(classify(0x2002_0000, 1).unwrap(), MemoryRegionKind::Mmio);
    }

    #[test]
    #[ignore = "requires the explicitly fingerprinted J-Link 6.98a DLL"]
    fn frozen_dll_reports_non_empty_device_flash_regions() {
        let path = PathBuf::from(
            env::var("JLINK_MCP_T_P2_PRG_DLL")
                .expect("JLINK_MCP_T_P2_PRG_DLL must name the frozen DLL"),
        );
        let device = env::var("JLINK_MCP_T_P2_PRG_DEVICE")
            .expect("JLINK_MCP_T_P2_PRG_DEVICE must name the configured device");
        let mut gateway = DllGateway::load(&path).expect("load frozen DLL");
        let regions = gateway
            .device_flash_regions(&device)
            .expect("device Flash regions");
        println!("device={device}; regions={regions:?}");
        assert!(!regions.is_empty());
        assert!(regions.iter().all(|region| region.length() > 0));
        if device == "Z20K146M" {
            let map = gateway.device_memory_map(&device).unwrap();
            let phase = MemoryRange::raw(0x2000_60e8, 1).unwrap();
            assert_eq!(map.classify(phase).unwrap(), MemoryRegionKind::Mmio);
            gateway.check_hss_read_ranges(&device, &[phase]).unwrap();
            assert_eq!(
                gateway
                    .device_memory_map(&device)
                    .unwrap()
                    .classify(phase)
                    .unwrap(),
                MemoryRegionKind::Mmio
            );
        }
        if device == "S32K144" {
            assert_eq!(
                regions,
                [
                    FlashRegion::new(0x0000_0000, 0x0008_0000).expect("program Flash"),
                    FlashRegion::new(0x1000_0000, 0x0001_0000).expect("data Flash"),
                ]
            );
            let memory_map = gateway
                .device_memory_map(&device)
                .expect("device Flash/RAM memory map");
            assert_eq!(
                memory_map
                    .classify(MemoryRange::raw(0x2000_0000, 4).expect("SRAM range"))
                    .expect("classified SRAM"),
                MemoryRegionKind::Ram
            );
            assert_eq!(
                memory_map
                    .classify(MemoryRange::raw(0x4000_0000, 4).expect("MMIO range"))
                    .expect("classified MMIO"),
                MemoryRegionKind::Mmio
            );
        }
    }

    #[test]
    #[ignore = "requires the explicitly fingerprinted J-Link 6.98a DLL and S32K144 target"]
    fn hardware_core_register_and_control_round_trip() -> Result<(), JlinkError> {
        let path = PathBuf::from(
            env::var("JLINK_MCP_T_P2_CTL_DLL")
                .expect("JLINK_MCP_T_P2_CTL_DLL must name the frozen DLL"),
        );
        let device = env::var("JLINK_MCP_T_P2_CTL_DEVICE")
            .expect("JLINK_MCP_T_P2_CTL_DEVICE must name the configured device");
        let serial = env::var("JLINK_MCP_T_P2_CTL_PROBE")
            .expect("JLINK_MCP_T_P2_CTL_PROBE must name the configured probe")
            .parse::<u32>()
            .expect("probe serial is u32");
        let spec =
            TargetConnectionSpec::new(device, TargetInterface::Swd, 4_000, Some(serial), None)
                .expect("target spec");
        let mut gateway = DllGateway::load(&path).expect("load frozen DLL");
        gateway.open_target(&spec)?;
        let mut original_r0 = None;
        let result = (|| {
            if gateway.resume_and_observe()? != TargetState::Running {
                return Err(hardware_control_error("测试前目标未稳定运行"));
            }
            let running_step = gateway
                .step_and_observe()
                .expect_err("running step must be rejected before JLINKARM_Step");
            if running_step.code != ErrorCode::InvalidStateTransition
                || gateway.observe_target_state()? != TargetState::Running
            {
                return Err(hardware_control_error(
                    "运行中 step 未保持目标运行或错误码不正确",
                ));
            }

            let entries = gateway.register_entries()?;
            for register in CoreRegister::ALL {
                if !entries.iter().any(|entry| entry.1 == register.jlink_name()) {
                    return Err(JlinkError::new(
                        ErrorCode::RegisterNotFound,
                        format!("S32K144 目录缺少 V1 寄存器 {}", register.canonical_name()),
                        false,
                    ));
                }
            }
            if gateway.halt_and_observe()? != TargetState::Halted {
                return Err(hardware_control_error("halt 未收口到 halted"));
            }

            let saved_r0 = gateway.read_register(CoreRegister::R0)?;
            original_r0 = Some(saved_r0);
            let changed_r0 = saved_r0 ^ 0xA5A5_5A5A;
            gateway.write_register(CoreRegister::R0, changed_r0)?;
            if gateway.read_register(CoreRegister::R0)? != changed_r0 {
                return Err(hardware_control_error("R0 写入后读取不一致"));
            }
            gateway.write_register(CoreRegister::R0, saved_r0)?;
            if gateway.read_register(CoreRegister::R0)? != saved_r0 {
                return Err(hardware_control_error("R0 原值恢复后读取不一致"));
            }
            original_r0 = None;

            let pc_before = gateway.read_register(CoreRegister::Pc)?;
            if gateway.step_and_observe()? != TargetState::Halted {
                return Err(hardware_control_error("step 后目标未保持 halted"));
            }
            let pc_after = gateway.read_register(CoreRegister::Pc)?;
            if pc_after == pc_before {
                return Err(hardware_control_error(format!(
                    "step 后 PC 未变化：0x{pc_before:08X}"
                )));
            }
            if gateway.reset_halt_and_observe()? != TargetState::Halted {
                return Err(hardware_control_error("reset after=halt 未收口到 halted"));
            }
            if gateway.reset_run_and_observe()? != TargetState::Running {
                return Err(hardware_control_error("reset after=run 未收口到 running"));
            }
            if gateway.halt_and_observe()? != TargetState::Halted
                || gateway.resume_and_observe()? != TargetState::Running
            {
                return Err(hardware_control_error("halt/resume 未完成状态往返"));
            }
            Ok(())
        })();
        let cleanup = (|| {
            if let Some(saved_r0) = original_r0 {
                gateway.halt_and_observe()?;
                gateway.write_register(CoreRegister::R0, saved_r0)?;
                if gateway.read_register(CoreRegister::R0)? != saved_r0 {
                    return Err(hardware_control_error("失败清理未能恢复 R0 原值"));
                }
            }
            if gateway.observe_target_state()? != TargetState::Running
                && gateway.reset_run_and_observe()? != TargetState::Running
            {
                return Err(hardware_control_error("失败清理未能恢复 CPU 运行"));
            }
            Ok(())
        })();
        gateway.close_target();
        cleanup?;
        result
    }

    fn hardware_control_error(message: impl Into<String>) -> JlinkError {
        JlinkError::new(ErrorCode::TargetRecoveryFailed, message, false)
    }
}
