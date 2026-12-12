//! Attach-first Windows client for the versioned local Worker transport.

use std::{
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use jlink_domain::{
    ControlRequest, DebugRequest, DebugResult, DispatchState, ErrorCode, HssRunSnapshot,
    HssStartPlan, IpcRequest, IpcResponse, JlinkError, ProgramRequest, ProtocolVersion, RequestId,
    SessionCommand, TargetConnectionSpec, ValidationAfter, ValidationReport, WorkerStatus,
    classify_worker_loss, read_ipc_frame, worker_endpoint_name, write_ipc_frame,
};
use serde_json::json;
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, GetLastError, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING},
    System::Pipes::WaitNamedPipeW,
};

#[path = "worker_diagnostics.rs"]
mod diagnostics;
use diagnostics::WorkerDiagnostics;
#[path = "worker_deadline.rs"]
mod deadline;
use deadline::DeadlinePipe;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);
const ATTACH_POLL: Duration = Duration::from_millis(20);
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Immutable process launch inputs for one probe-specific Worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerLaunchSpec {
    /// Path to the built `jlink-worker.exe`.
    pub executable: PathBuf,
    /// Directory containing stable probe lease files.
    pub lease_root: PathBuf,
    /// Project-local root for capture files, before probe identity partitioning.
    pub capture_root: PathBuf,
    /// Configured probe serial or other unique local identity.
    pub probe_identity: String,
    /// Identity-validated J-Link DLL path.
    pub dll_path: PathBuf,
    /// Actual validated SHA-256 of the selected J-Link x64 DLL.
    pub dll_sha256: String,
}

/// Result of attaching to an existing Worker or starting the unique owner.
pub struct WorkerAttachment {
    /// Client bound to the stable probe endpoint.
    pub client: WorkerClient,
    /// Status observed after attachment completed.
    pub status: WorkerStatus,
    /// Whether this call started the authoritative Worker.
    pub spawned: bool,
    child: Option<Child>,
}

// A Windows teardown hook delayed a successful exit by 31.1 s after the
// disconnect ACK. This bound applies only to an acknowledged, owned child.
const EXIT_WAIT_MS: u32 = 40_000;

impl WorkerAttachment {
    pub(crate) fn disconnect(slot: &mut Option<Self>) -> Result<(), JlinkError> {
        Self::disconnect_with_limit(slot, EXIT_WAIT_MS)
    }

    fn disconnect_with_limit(slot: &mut Option<Self>, limit_ms: u32) -> Result<(), JlinkError> {
        let Some(attachment) = slot.as_ref() else {
            return Ok(());
        };
        // A rejected disconnect (e.g. active HSS) must retain the live session.
        attachment.client.disconnect()?;
        // After acknowledgement never send a second command to the retiring
        // endpoint, even if the process subsequently fails during DLL unload.
        slot.take()
            .expect("disconnect was acknowledged")
            .wait_for_exit(limit_ms)
    }

    /// Returns the spawned process handle when this call created the Worker.
    pub fn spawned_child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    /// Requests bounded graceful cleanup and waits for an owned Worker to exit.
    ///
    /// # Errors
    ///
    /// Returns a stable cleanup, transport, protocol, or process-wait error.
    pub fn shutdown(&mut self) -> Result<(), JlinkError> {
        self.client.shutdown()?;
        self.wait_for_exit(EXIT_WAIT_MS)
    }

    fn wait_for_exit(&mut self, limit_ms: u32) -> Result<(), JlinkError> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        // Wait on the exact child, avoiding the race between polling and checking
        // a separate deadline. Never terminate or resend a command after an ACK.
        let started = Instant::now();
        // SAFETY: the child owns this synchronization handle for the entire wait.
        let observed = unsafe { WaitForSingleObject(child.as_raw_handle(), limit_ms) };
        let message = match observed {
            WAIT_OBJECT_0 => match child.wait() {
                Ok(status) if status.success() => return Ok(()),
                Ok(status) => format!("jlink-worker 在关闭期间异常退出：{status}"),
                Err(error) => format!("无法读取 jlink-worker 退出状态：{error}"),
            },
            WAIT_TIMEOUT => format!("jlink-worker 已确认关闭，但未在 {limit_ms} ms 内退出"),
            _ => format!(
                "无法等待 jlink-worker 退出：{}",
                std::io::Error::last_os_error()
            ),
        };
        let error = JlinkError::new(ErrorCode::WorkerUnavailable, message, false)
            .with_detail("worker_pid", json!(child.id()))
            .with_detail("worker_shutdown_acknowledged", json!(true))
            .with_detail("exit_wait_limit_ms", json!(limit_ms))
            .with_detail("exit_wait_elapsed_ms", json!(started.elapsed().as_millis()))
            .with_detail("wait_result", json!(observed));
        Err(self.client.transport_error(error))
    }
}

/// Stateless request client for one stable Worker named-pipe endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerClient {
    endpoint: String,
    diagnostics: Option<WorkerDiagnostics>,
}

impl WorkerClient {
    /// Derives the endpoint without embedding the raw probe identity.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::ConfigInvalid`] when the identity is blank.
    pub fn for_probe(identity: &str) -> Result<Self, JlinkError> {
        Ok(Self {
            endpoint: worker_endpoint_name(identity)?,
            diagnostics: None,
        })
    }

    /// Returns the internal endpoint for diagnostics and process tests.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Reads the authoritative Worker process identity without touching the DLL.
    ///
    /// # Errors
    ///
    /// Returns a stable transport, protocol, or Worker error.
    pub fn status(&self) -> Result<WorkerStatus, JlinkError> {
        let response = self.request(SessionCommand::Status, |request| request)?;
        response_result(response).and_then(|value| {
            serde_json::from_value(value).map_err(|error| {
                JlinkError::new(
                    ErrorCode::IpcProtocolError,
                    format!("Worker 状态响应无效：{error}"),
                    false,
                )
            })
        })
    }

    /// Establishes the only active target using explicit immutable inputs.
    ///
    /// # Errors
    ///
    /// Returns a stable configuration, connection, recovery, validation, or
    /// transport error without selecting a different probe or interface.
    pub fn connect(&self, target: &TargetConnectionSpec) -> Result<WorkerStatus, JlinkError> {
        let response = self.request(SessionCommand::Connect, |request| {
            request.with_target(target.clone())
        })?;
        response_result(response).and_then(|value| {
            serde_json::from_value(value).map_err(|error| {
                JlinkError::new(
                    ErrorCode::IpcProtocolError,
                    format!("Worker 连接响应无效：{error}"),
                    false,
                )
            })
        })
    }

    /// Performs a fresh explicit environment validation pass.
    ///
    /// # Errors
    ///
    /// Returns a stable configuration, connection, or transport error when a
    /// validation report cannot be completed.
    pub fn validate(
        &self,
        target: &TargetConnectionSpec,
        after: Option<ValidationAfter>,
    ) -> Result<ValidationReport, JlinkError> {
        let response = self.request(SessionCommand::Validate, |request| {
            let request = request.with_target(target.clone());
            match after {
                Some(after) => request.with_validation_after(after),
                None => request,
            }
        })?;
        response_result(response).and_then(|value| {
            serde_json::from_value(value).map_err(|error| {
                JlinkError::new(
                    ErrorCode::IpcProtocolError,
                    format!("Worker 验证响应无效：{error}"),
                    false,
                )
            })
        })
    }

    /// Executes one typed Flash request against the already connected target.
    ///
    /// # Errors
    ///
    /// Returns a stable boundary, conflict, target, verification, transport, or
    /// execution-uncertain error. A successful response must be an empty object.
    pub fn program(
        &self,
        target: &TargetConnectionSpec,
        program: &ProgramRequest,
    ) -> Result<(), JlinkError> {
        let command = match program {
            ProgramRequest::Flash { .. } => SessionCommand::Flash,
            ProgramRequest::Erase { .. } => SessionCommand::Erase,
            ProgramRequest::Verify { .. } => SessionCommand::Verify,
        };
        let value = response_result(self.request(command, |request| {
            request
                .with_target(target.clone())
                .with_program(program.clone())
        })?)?;
        if value.as_object().is_none_or(|object| !object.is_empty()) {
            return Err(JlinkError::new(
                ErrorCode::IpcProtocolError,
                "Worker 烧录响应必须是空对象",
                false,
            ));
        }
        Ok(())
    }

    /// Executes one typed raw-memory or ELF-bound variable request.
    ///
    /// # Errors
    ///
    /// Returns a stable boundary, identity, target, verification, transport, or
    /// execution-uncertain error.
    pub fn debug(
        &self,
        target: &TargetConnectionSpec,
        debug: &DebugRequest,
    ) -> Result<DebugResult, JlinkError> {
        let command = match debug {
            DebugRequest::ReadMemory { .. } => SessionCommand::ReadMemory,
            DebugRequest::WriteMemory { .. } => SessionCommand::WriteMemory,
            DebugRequest::ReadVariable { .. } => SessionCommand::ReadVariable,
            DebugRequest::WriteVariable { .. } => SessionCommand::WriteVariable,
            DebugRequest::ReadRegister { .. } => SessionCommand::ReadRegister,
            DebugRequest::WriteRegister { .. } => SessionCommand::WriteRegister,
        };
        let value = response_result(self.request(command, |request| {
            request
                .with_target(target.clone())
                .with_debug(debug.clone())
        })?)?;
        serde_json::from_value(value).map_err(|error| {
            JlinkError::new(
                ErrorCode::IpcProtocolError,
                format!("Worker 变量/内存响应无效：{error}"),
                false,
            )
        })
    }

    /// Executes one explicit target-control action against the active target.
    ///
    /// # Errors
    ///
    /// Returns a stable conflict, state, recovery, transport, or
    /// execution-uncertain error. Success is always an empty object.
    pub fn control(
        &self,
        target: &TargetConnectionSpec,
        control: ControlRequest,
    ) -> Result<(), JlinkError> {
        let value = response_result(self.request(SessionCommand::Control, |request| {
            request.with_target(target.clone()).with_control(control)
        })?)?;
        if value.as_object().is_none_or(|object| !object.is_empty()) {
            return Err(JlinkError::new(
                ErrorCode::IpcProtocolError,
                "Worker 目标控制响应必须是空对象",
                false,
            ));
        }
        Ok(())
    }

    /// Requests a clean Worker exit after its current response is flushed.
    ///
    /// # Errors
    ///
    /// Returns a stable transport, protocol, or Worker error.
    pub fn disconnect(&self) -> Result<(), JlinkError> {
        let value = response_result(self.request(SessionCommand::Disconnect, |request| request)?)?;
        if value.as_object().is_none_or(|object| !object.is_empty()) {
            return Err(JlinkError::new(
                ErrorCode::IpcProtocolError,
                "Worker 断开响应必须是空对象",
                false,
            ));
        }
        Ok(())
    }

    /// Stops active HSS safely, disconnects the target, and terminates the Worker.
    ///
    /// # Errors
    ///
    /// Returns a stable transport, protocol, HSS cleanup, or target disconnect error.
    pub fn shutdown(&self) -> Result<(), JlinkError> {
        let value = response_result(self.request(SessionCommand::Shutdown, |request| request)?)?;
        if value.as_object().is_none_or(|object| !object.is_empty()) {
            return Err(JlinkError::new(
                ErrorCode::IpcProtocolError,
                "Worker 关闭响应必须是空对象",
                false,
            ));
        }
        Ok(())
    }

    /// Starts one fixed-duration HSS plan or recovers its idempotent identity.
    ///
    /// # Errors
    ///
    /// Returns a stable preflight, start, protocol, transport, or Worker error.
    pub fn start_hss(
        &self,
        target: &TargetConnectionSpec,
        plan: &HssStartPlan,
        capture_max_bytes: u64,
    ) -> Result<HssRunSnapshot, JlinkError> {
        let response = self.request(SessionCommand::HssStart, |request| {
            request
                .with_target(target.clone())
                .with_hss_start(plan.clone())
                .with_capture_max_bytes(capture_max_bytes)
        })?;
        response_result(response).and_then(parse_hss_snapshot)
    }

    /// Polls the internal Worker-owned status for one known capture identity.
    ///
    /// # Errors
    ///
    /// Returns a stable identity, protocol, transport, or Worker error.
    pub fn hss_status(&self, capture_id: &str) -> Result<HssRunSnapshot, JlinkError> {
        let response = self.request(SessionCommand::HssStatus, |request| {
            request.with_capture_id(capture_id)
        })?;
        response_result(response).and_then(parse_hss_snapshot)
    }

    /// Polls the internal Worker-owned status through an Agent recovery key.
    ///
    /// # Errors
    ///
    /// Returns a stable identity, protocol, transport, or Worker error.
    pub fn hss_status_by_key(&self, capture_key: &str) -> Result<HssRunSnapshot, JlinkError> {
        let response = self.request(SessionCommand::HssStatus, |request| {
            request.with_capture_key(capture_key)
        })?;
        response_result(response).and_then(parse_hss_snapshot)
    }

    fn request<F>(&self, command: SessionCommand, configure: F) -> Result<IpcResponse, JlinkError>
    where
        F: FnOnce(IpcRequest) -> IpcRequest,
    {
        self.request_with_timeout(command, configure, request_timeout(command))
    }

    fn request_with_timeout<F>(
        &self,
        command: SessionCommand,
        configure: F,
        timeout: Duration,
    ) -> Result<IpcResponse, JlinkError>
    where
        F: FnOnce(IpcRequest) -> IpcRequest,
    {
        let request_id = RequestId::new(format!(
            "{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ))?;
        let request = configure(IpcRequest::new(
            ProtocolVersion::V1,
            request_id.clone(),
            command,
        ));
        let mut pipe = open_pipe(&self.endpoint, 100, Instant::now() + timeout)
            .map_err(|error| self.transport_error(error))?;
        let result = write_ipc_frame(&mut pipe, &request)
            .and_then(|()| read_ipc_frame::<_, IpcResponse>(&mut pipe));
        let response = result.map_err(|error| {
            let mut failure = dispatched_request_error(command, &error);
            if pipe.timed_out {
                failure.retryable = false;
                failure = failure.with_detail("request_timeout_ms", json!(timeout.as_millis()))
                    .with_detail("worker_timeout_action", self.diagnostics.as_ref().map_or_else(
                        || json!({"terminated": false, "reason": "Worker ownership not established"}),
                        WorkerDiagnostics::terminate_timed_out_child,
                    ));
            }
            self.transport_error(failure)
        })?;
        response
            .validate()
            .map_err(|error| self.transport_error(dispatched_request_error(command, &error)))?;
        if response.protocol_version != ProtocolVersion::V1 || response.request_id != request_id {
            let error = JlinkError::new(
                ErrorCode::IpcProtocolError,
                "Worker 响应版本或 request_id 与请求不一致",
                false,
            );
            return Err(self.transport_error(dispatched_request_error(command, &error)));
        }
        Ok(response)
    }

    fn transport_error(&self, error: JlinkError) -> JlinkError {
        match &self.diagnostics {
            Some(diagnostics) => diagnostics.enrich(error),
            None => error,
        }
    }
}

fn parse_hss_snapshot(value: serde_json::Value) -> Result<HssRunSnapshot, JlinkError> {
    serde_json::from_value(value).map_err(|error| {
        JlinkError::new(
            ErrorCode::IpcProtocolError,
            format!("Worker HSS 状态响应无效：{error}"),
            false,
        )
    })
}

/// Attaches to an existing Worker before starting a new process for the probe.
///
/// # Errors
///
/// Returns immediately for non-connectivity protocol errors. After a spawn, it
/// returns [`ErrorCode::WorkerUnavailable`] when the process exits early or the
/// endpoint does not become reachable before the fixed deadline.
#[allow(clippy::too_many_lines)]
pub fn attach_or_spawn(spec: &WorkerLaunchSpec) -> Result<WorkerAttachment, JlinkError> {
    let mut client = WorkerClient::for_probe(&spec.probe_identity)?;
    let diagnostic_root = spec
        .lease_root
        .join("diagnostics")
        .join(jlink_domain::probe_identity_hash(&spec.probe_identity)?);
    match client.status() {
        Ok(status) => {
            ensure_current_parent(&status)?;
            ensure_current_dll(&status, &spec.dll_sha256)?;
            client.diagnostics = Some(WorkerDiagnostics::new(
                &diagnostic_root,
                status.worker_pid,
                &spec.dll_sha256,
            ));
            return Ok(WorkerAttachment {
                client,
                status,
                spawned: false,
                child: None,
            });
        }
        Err(error) if error.code != ErrorCode::WorkerUnavailable => return Err(error),
        Err(_) => {}
    }

    let mut command = Command::new(&spec.executable);
    command
        .arg("--lease-root")
        .arg(&spec.lease_root)
        .arg("--capture-root")
        .arg(&spec.capture_root)
        .arg("--probe")
        .arg(&spec.probe_identity)
        .arg("--dll")
        .arg(&spec.dll_path)
        .arg("--dll-sha256")
        .arg(&spec.dll_sha256)
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = command.spawn().map_err(|error| {
        JlinkError::new(
            ErrorCode::WorkerUnavailable,
            format!("无法启动 jlink-worker：{error}"),
            true,
        )
    })?;

    let mut diagnostics = WorkerDiagnostics::new(&diagnostic_root, child.id(), &spec.dll_sha256);
    if let Err(error) = diagnostics.retain_child(&child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let Some(stderr) = child.stderr.take() else {
        // A newly spawned process has not received a target request yet.
        let _ = child.kill();
        let _ = child.wait();
        return Err(JlinkError::new(
            ErrorCode::WorkerUnavailable,
            "New Worker did not expose the requested diagnostic pipe",
            false,
        ));
    };
    if let Err(error) = diagnostics.capture_stderr(stderr) {
        // No target request has been sent to this newly created Worker.
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    client.diagnostics = Some(diagnostics);
    let deadline = Instant::now() + ATTACH_TIMEOUT;
    loop {
        match client.status() {
            Ok(status) => {
                ensure_current_dll(&status, &spec.dll_sha256)?;
                if status.worker_pid != child.id() {
                    stop_non_authoritative_child(&mut child)?;
                    ensure_current_parent(&status)?;
                    client.diagnostics = Some(WorkerDiagnostics::new(
                        &diagnostic_root,
                        status.worker_pid,
                        &spec.dll_sha256,
                    ));
                    return Ok(WorkerAttachment {
                        client,
                        status,
                        spawned: false,
                        child: None,
                    });
                }
                return Ok(WorkerAttachment {
                    client,
                    status,
                    spawned: true,
                    child: Some(child),
                });
            }
            Err(error) if error.code != ErrorCode::WorkerUnavailable => return Err(error),
            Err(_) => {}
        }
        if let Some(status) = child.try_wait().map_err(|error| {
            JlinkError::new(
                ErrorCode::WorkerUnavailable,
                format!("无法检查 jlink-worker 状态：{error}"),
                true,
            )
        })? {
            return Err(client.transport_error(JlinkError::new(
                ErrorCode::WorkerUnavailable,
                format!("jlink-worker 在建立端点前退出：{status}"),
                true,
            )));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(JlinkError::new(
                ErrorCode::WorkerUnavailable,
                "jlink-worker 未在 5 秒内建立本机端点",
                true,
            ));
        }
        thread::sleep(ATTACH_POLL);
    }
}

fn ensure_current_dll(status: &WorkerStatus, expected_sha256: &str) -> Result<(), JlinkError> {
    if status.dll_sha256.eq_ignore_ascii_case(expected_sha256) {
        return Ok(());
    }
    Err(JlinkError::new(
        ErrorCode::OperationConflict,
        "活动 Worker 持有的 J-Link DLL 与当前配置不一致，请先关闭旧 Worker",
        true,
    )
    .with_detail("worker_dll_sha256", json!(status.dll_sha256))
    .with_detail("configured_dll_sha256", json!(expected_sha256)))
}

fn ensure_current_parent(status: &WorkerStatus) -> Result<(), JlinkError> {
    let current_pid = std::process::id();
    if status.parent_pid == current_pid {
        return Ok(());
    }
    Err(JlinkError::new(
        ErrorCode::ProbeBusy,
        "该探针由另一个 MCP/Worker 生命周期占用，不支持接管",
        true,
    )
    .with_detail("owner_parent_pid", json!(status.parent_pid))
    .with_detail("requester_pid", json!(current_pid)))
}

/// Ensures a process that lost the endpoint race cannot outlive its attachment attempt.
fn stop_non_authoritative_child(child: &mut Child) -> Result<(), JlinkError> {
    let status = child.try_wait().map_err(|error| {
        JlinkError::new(
            ErrorCode::WorkerUnavailable,
            format!("无法检查非权威 jlink-worker 状态：{error}"),
            true,
        )
    })?;
    if status.is_some() {
        return Ok(());
    }
    child.kill().map_err(|error| {
        JlinkError::new(
            ErrorCode::WorkerUnavailable,
            format!("无法终止非权威 jlink-worker：{error}"),
            true,
        )
    })?;
    child.wait().map_err(|error| {
        JlinkError::new(
            ErrorCode::WorkerUnavailable,
            format!("无法回收非权威 jlink-worker：{error}"),
            true,
        )
    })?;
    Ok(())
}

fn response_result(response: IpcResponse) -> Result<serde_json::Value, JlinkError> {
    match (response.result, response.error) {
        (Some(value), None) => Ok(value),
        (None, Some(error)) => Err(error),
        _ => Err(JlinkError::new(
            ErrorCode::InvalidResponse,
            "Worker 响应必须且只能包含 result 或 error",
            false,
        )),
    }
}

/// Opens a cancelable byte-mode named pipe after waiting for one server instance.
fn open_pipe(
    endpoint: &str,
    timeout_ms: u32,
    deadline: Instant,
) -> Result<DeadlinePipe, JlinkError> {
    let wide: Vec<u16> = Path::new(endpoint)
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: `wide` is a valid NUL-terminated pipe path for this synchronous call.
    let available = unsafe { WaitNamedPipeW(wide.as_ptr(), timeout_ms) };
    if available == 0 {
        return Err(last_worker_error("Worker 端点当前不可用"));
    }
    // SAFETY: all pointers are valid, the path remains alive, and ownership of a
    // successful handle is immediately transferred to `OwnedHandle`.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(last_worker_error("无法连接 Worker 端点"));
    }
    // SAFETY: `raw` is a unique valid handle returned by CreateFileW.
    let owned = unsafe { OwnedHandle::from_raw_handle(raw) };
    Ok(DeadlinePipe::new(owned, deadline))
}

fn request_timeout(command: SessionCommand) -> Duration {
    match command {
        SessionCommand::Flash | SessionCommand::Erase | SessionCommand::Verify => {
            Duration::from_secs(300)
        }
        SessionCommand::Shutdown => Duration::from_secs(2),
        SessionCommand::Status | SessionCommand::HssStatus => Duration::from_secs(5),
        _ => Duration::from_secs(30),
    }
}

fn last_worker_error(context: &str) -> JlinkError {
    // SAFETY: GetLastError has no preconditions and is called at the failure site.
    let code = unsafe { GetLastError() };
    JlinkError::new(
        ErrorCode::WorkerUnavailable,
        format!("{context}（Windows 错误 {code}）"),
        true,
    )
}

fn dispatched_request_error(command: SessionCommand, error: &JlinkError) -> JlinkError {
    classify_worker_loss(command.execution_kind(), DispatchState::Dispatched)
        .expect("dispatched operation has a stable worker-loss classification")
        .with_detail("transport_error", json!(error.to_string()))
}

#[cfg(test)]
mod tests {
    use jlink_domain::{ErrorCode, JlinkError, SessionCommand};

    use super::{WorkerClient, dispatched_request_error};

    #[test]
    fn silent_peer_child() {
        use std::{
            fs::File,
            os::windows::{
                ffi::OsStrExt,
                io::{FromRawHandle, OwnedHandle},
            },
        };
        use windows_sys::Win32::{
            Foundation::INVALID_HANDLE_VALUE,
            Storage::FileSystem::PIPE_ACCESS_DUPLEX,
            System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT},
        };
        let Some(endpoint) = std::env::var_os("JLINK_TEST_SILENT_PIPE") else {
            return;
        };
        let wide: Vec<u16> = endpoint.encode_wide().chain(Some(0)).collect();
        // SAFETY: all pointers are valid for this call; one private test pipe.
        let raw = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(raw, INVALID_HANDLE_VALUE);
        // SAFETY: this function owns the newly created pipe handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(raw) };
        std::fs::write(std::env::var_os("JLINK_TEST_READY").unwrap(), b"ready").unwrap();
        // SAFETY: raw remains valid and this is a synchronous server pipe.
        unsafe {
            ConnectNamedPipe(raw, std::ptr::null_mut());
        }
        let mut file = File::from(owned);
        let request: jlink_domain::IpcRequest = jlink_domain::read_ipc_frame(&mut file).unwrap();
        if request.command == SessionCommand::Disconnect {
            let mode = std::env::var("JLINK_TEST_PEER_MODE").unwrap();
            let reply = if mode == "reject" {
                super::IpcResponse::failure(
                    request.protocol_version,
                    request.request_id,
                    JlinkError::new(ErrorCode::OperationConflict, "active capture", false),
                )
            } else {
                super::IpcResponse::success(
                    request.protocol_version,
                    request.request_id,
                    serde_json::json!({}),
                )
            };
            super::write_ipc_frame(&mut file, &reply).unwrap();
            // The pipe response precedes process teardown, as in the real Worker.
            let delay = match mode.as_str() {
                "slow" => 2300,
                "historical" => 31_124,
                _ => 150,
            };
            std::thread::sleep(std::time::Duration::from_millis(delay));
            if mode == "fail" {
                std::process::exit(7);
            }
            std::fs::write(std::env::var_os("JLINK_TEST_DONE").unwrap(), b"done").unwrap();
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    #[test]
    fn unresponsive_owned_worker_is_terminated_with_uncertain_execution() {
        check_unresponsive_peer(true);
        check_unresponsive_peer(false);
    }

    fn spawn_peer(
        root: &std::path::Path,
        mode: &str,
        owned: bool,
    ) -> (WorkerClient, std::process::Child) {
        use std::{
            process::{Command, Stdio},
            time::{Duration, Instant},
        };
        let mut client =
            WorkerClient::for_probe(&format!("{mode}-{}", std::process::id())).unwrap();
        let ready = root.join("ready");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "worker_client::tests::silent_peer_child"])
            .env("JLINK_TEST_SILENT_PIPE", client.endpoint())
            .env("JLINK_TEST_READY", &ready)
            .env("JLINK_TEST_PEER_MODE", mode)
            .env("JLINK_TEST_DONE", root.join("done"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut diagnostics = super::WorkerDiagnostics::new(root, child.id(), &"00".repeat(32));
        if owned {
            diagnostics.retain_child(&child).unwrap();
        }
        client.diagnostics = Some(diagnostics);
        let started = Instant::now();
        while !ready.exists() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !ready.exists() {
            let _ = child.kill();
            panic!("test peer did not start");
        }
        (client, child)
    }

    #[test]
    #[ignore = "requires a built worker and selected DLL; never opens a probe"]
    fn real_worker_disconnect_handoff_without_target() {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
        };

        let root = tempfile::tempdir().unwrap();
        let spec = super::WorkerLaunchSpec {
            executable: std::env::var_os("JLINK_TEST_WORKER").unwrap().into(),
            lease_root: root.path().join("leases"),
            capture_root: root.path().join("captures"),
            probe_identity: format!("offline-handoff-{}", std::process::id()),
            dll_path: std::env::var_os("JLINK_MCP_T_P3_ABI_DLL").unwrap().into(),
            dll_sha256: std::env::var("JLINK_TEST_DLL_SHA256").unwrap(),
        };
        let mut pending_at_ack = 0;
        let mut exit_ms = Vec::new();
        for round in 0..20 {
            let mut worker = super::attach_or_spawn(&spec).unwrap();
            assert!(worker.spawned && worker.status.dll_loaded);
            assert_eq!(
                worker.status.connection_state,
                jlink_domain::ConnectionState::Disconnected
            );
            if round % 2 == 0 {
                // Observe the old acknowledgement boundary, then reap before reusing the endpoint.
                worker.client.disconnect().unwrap();
                let child = worker.spawned_child_mut().unwrap();
                pending_at_ack += usize::from(child.try_wait().unwrap().is_none());
                let started = std::time::Instant::now();
                worker.wait_for_exit(super::EXIT_WAIT_MS).unwrap();
                exit_ms.push(started.elapsed().as_millis());
            } else {
                let process = worker
                    .spawned_child_mut()
                    .unwrap()
                    .as_handle()
                    .try_clone_to_owned()
                    .unwrap();
                super::WorkerAttachment::disconnect(&mut Some(worker)).unwrap();
                // SAFETY: the duplicate stays live and has synchronization rights.
                let observed = unsafe { WaitForSingleObject(process.as_raw_handle(), 0) };
                assert_eq!(observed, WAIT_OBJECT_0);
            }
        }
        eprintln!(
            "worker still running at IPC acknowledgement: {pending_at_ack}/10; after disconnect: 0/10; exit_wait_ms={exit_ms:?}"
        );
    }

    fn disconnect_peer(root: &std::path::Path, mode: &str) -> super::WorkerAttachment {
        let (client, child) = spawn_peer(root, mode, true);
        super::WorkerAttachment {
            client,
            spawned: true,
            status: super::WorkerStatus {
                worker_pid: child.id(),
                parent_pid: std::process::id(),
                probe_identity_hash: String::new(),
                dll_loaded: false,
                dll_sha256: String::new(),
                connection_state: jlink_domain::ConnectionState::Connected,
                target_state: jlink_domain::TargetState::Unknown,
                target_id: None,
                hss_active: mode == "reject",
                validation_cached: false,
                validation_runs: 0,
                recovery_notifications: vec![],
            },
            child: Some(child),
        }
    }

    #[test]
    #[ignore = "simulates the 31.124 s Windows exit delay without a DLL or probe"]
    fn historical_exit_delay_after_ack_succeeds() {
        let root = tempfile::tempdir().unwrap();
        let mut slot = Some(disconnect_peer(root.path(), "historical"));
        let started = std::time::Instant::now();
        super::WorkerAttachment::disconnect(&mut slot).unwrap();
        eprintln!(
            "acknowledged disconnect elapsed_ms={}",
            started.elapsed().as_millis()
        );
        assert!(slot.is_none());
        assert!(root.path().join("done").exists());
    }

    #[test]
    fn timeout_after_ack_does_not_kill_or_reuse_the_child() {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
        };
        let root = tempfile::tempdir().unwrap();
        let mut worker = disconnect_peer(root.path(), "timeout");
        let process = worker
            .spawned_child_mut()
            .unwrap()
            .as_handle()
            .try_clone_to_owned()
            .unwrap();
        let mut slot = Some(worker);
        let error = super::WorkerAttachment::disconnect_with_limit(&mut slot, 1).unwrap_err();
        assert!(slot.is_none());
        assert_eq!(error.code, ErrorCode::WorkerUnavailable);
        assert!(!error.retryable);
        let details = error.details.unwrap();
        assert_eq!(details["worker_shutdown_acknowledged"], true);
        assert_eq!(
            details["wait_result"],
            windows_sys::Win32::Foundation::WAIT_TIMEOUT
        );
        assert_eq!(details["exit_wait_limit_ms"], 1);
        // SAFETY: the duplicated child handle outlives this bounded wait.
        let result = unsafe { WaitForSingleObject(process.as_raw_handle(), super::EXIT_WAIT_MS) };
        assert_eq!(result, WAIT_OBJECT_0);
        assert!(root.path().join("done").exists());
    }

    #[test]
    fn disconnect_waits_for_exit_and_keeps_only_rejected_sessions() {
        for mode in ["clean", "slow", "fail", "reject"] {
            let root = tempfile::tempdir().unwrap();
            let mut slot = Some(disconnect_peer(root.path(), mode));
            let result = super::WorkerAttachment::disconnect(&mut slot);
            assert_eq!(slot.is_some(), mode == "reject");
            match mode {
                "clean" | "slow" => {
                    result.unwrap();
                    assert!(root.path().join("done").exists());
                }
                "fail" => assert_eq!(result.unwrap_err().code, ErrorCode::WorkerUnavailable),
                _ => {
                    assert_eq!(result.unwrap_err().code, ErrorCode::OperationConflict);
                    slot.unwrap().child.unwrap().wait().unwrap();
                }
            }
        }
    }

    fn check_unresponsive_peer(owned: bool) {
        use std::time::{Duration, Instant};
        let root = tempfile::tempdir().unwrap();
        let (client, mut child) = spawn_peer(root.path(), "silent", owned);
        let started = Instant::now();
        let error = client
            .request_with_timeout(SessionCommand::HssStart, |r| r, Duration::from_millis(100))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ExecutionUncertain);
        assert!(!error.retryable);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(child.try_wait().unwrap().is_some(), owned);
        if owned {
            assert_eq!(
                error.details.unwrap()["worker_timeout_action"]["terminated"],
                true
            );
        } else {
            // Test teardown owns the helper, while the client deliberately does not.
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    #[test]
    fn endpoint_is_stable_without_exposing_probe_identity() {
        let first = WorkerClient::for_probe("260106173").expect("endpoint");
        let second = WorkerClient::for_probe("260106173").expect("endpoint");
        assert_eq!(first, second);
        assert!(first.endpoint().starts_with(r"\\.\pipe\jlink-mcp-v1-"));
        assert!(!first.endpoint().contains("260106173"));
    }

    #[test]
    fn dispatched_side_effect_is_uncertain_but_verify_remains_retryable() {
        let transport = || JlinkError::new(ErrorCode::IpcProtocolError, "pipe closed", false);
        for command in [
            SessionCommand::Flash,
            SessionCommand::HssStart,
            SessionCommand::WriteVariable,
            SessionCommand::WriteMemory,
            SessionCommand::Control,
        ] {
            let error = dispatched_request_error(command, &transport());
            assert_eq!(error.code, ErrorCode::ExecutionUncertain);
            assert!(!error.retryable);
        }
        let verify = dispatched_request_error(SessionCommand::Verify, &transport());
        assert_eq!(verify.code, ErrorCode::WorkerUnavailable);
        assert!(verify.retryable);
    }
}
