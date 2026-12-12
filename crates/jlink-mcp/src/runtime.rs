//! Process-owned configuration and Worker orchestration behind the MCP boundary.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use jlink_capture::{
    CaptureChangesQuery, CaptureEvent, CaptureSnapshot, CaptureStore, CaptureWindow,
    CaptureWindowMode, CaptureWindowQuery, around_event_page, capture_events, changes,
    decode_cursor, encode_cursor, event_change_relations, overview, window,
};
use jlink_domain::{
    AccessLayout, AccessPlan, ConnectionState, ControlAfter, ControlRequest, CoreRegister,
    DebugRequest, DebugResult, ElementSlice, ErrorCode, FirmwareIdentityPlan, FirmwareImage,
    FlashRange, HssEvidenceKind, HssRawEndianness, HssRawSelector, HssRawValueType, HssReturnWhen,
    HssRunSnapshot, HssRunState, HssSelectorPlan, HssStartPlan, HssThresholdRule, JlinkError,
    MemoryRange, ProfileConflict, ProfileConflictSeverity, ProfileSource, ProfileSourceKind,
    ProgramAfter, ProgramRequest, TargetConnectionSpec, TargetInterface, ValidationAfter,
    VariableSelector, WorkerStatus, WriteVerify, canonical_device_name, probe_identity_hash,
};
use serde_json::{Map, Value, json};

use crate::{
    config::{
        CaptureConfig, ConfigFile, ConfigPaths, ConfigScope, ConfigSetState, ConfigSource,
        FirmwareConfig, FlashProfileConfig, JlinkConfig, ProbeConfig, ProfileRegionConfig,
        ResolvedConfig, SymbolsConfig, TargetConfig, apply_session_patch, config_set,
        inspect_config, resolve_config_with_session, validate_dll_identity,
    },
    discovery::{DiscoveryDiagnostic, ProjectDiscovery, discover_project},
    mcp::{ToolCall, ToolDispatcher},
    symbols::{SymbolCache, SymbolIndex},
    worker_client::{WorkerAttachment, WorkerLaunchSpec, attach_or_spawn},
};

/// Single-writer process runtime for configuration and the active Worker attachment.
pub struct Runtime {
    config_paths: ConfigPaths,
    worker_executable: PathBuf,
    lease_root: PathBuf,
    capture_root: PathBuf,
    attachment: Option<WorkerAttachment>,
    symbol_cache: SymbolCache,
    session_config: ConfigFile,
}

struct CursorPageContext<'a> {
    snapshot: &'a CaptureSnapshot,
    arguments: &'a Value,
    ordering: &'a str,
    offset: usize,
    row_count: usize,
    truncated: bool,
    emitted_series: &'a [String],
    structured: Map<String, Value>,
}

impl Runtime {
    /// Builds the runtime from explicit local paths.
    #[must_use]
    pub fn new(config_paths: ConfigPaths, worker_executable: PathBuf, lease_root: PathBuf) -> Self {
        let capture_root = project_capture_root(&config_paths.project);
        Self {
            config_paths,
            worker_executable,
            lease_root,
            capture_root,
            attachment: None,
            symbol_cache: SymbolCache::new(),
            session_config: ConfigFile::default(),
        }
    }

    /// Builds the immutable HSS sampling plan without calling the DLL or target.
    ///
    /// This is the production planning boundary consumed by the Worker scheduler
    /// in P3-4.3; it does not report a capture as started.
    ///
    /// # Errors
    ///
    /// Returns stable configuration, image, DWARF, selector, value, identity, or
    /// HSS capability errors when the request cannot form one fixed sampling frame.
    #[allow(clippy::too_many_lines)]
    pub fn prepare_hss_start(&mut self, arguments: &Value) -> Result<HssStartPlan, JlinkError> {
        let config = crate::config::offline_config(
            &self.session_config,
            &self.config_paths,
            &self.discover().config,
        )?;
        let readable_ram = config
            .profile
            .map(|profile| profile.readable_ram)
            .unwrap_or_default()
            .into_iter()
            .map(|region| {
                jlink_domain::MemoryRegion::new(
                    region.address,
                    region.length,
                    jlink_domain::MemoryRegionKind::Ram,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let variables = arguments
            .get("variables")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                JlinkError::new(
                    ErrorCode::ValueInvalid,
                    "HSS variables 必须是非空顶层选择项数组",
                    false,
                )
            })?;
        let mut symbol_context: Option<(Arc<SymbolIndex>, FirmwareIdentityPlan)> = None;
        let mut selectors = Vec::with_capacity(variables.len());
        for (index, variable) in variables.iter().enumerate() {
            if variable.get("kind").and_then(Value::as_str) == Some("raw_address") {
                let address = parse_address(
                    variable
                        .get("address")
                        .and_then(Value::as_str)
                        .ok_or_else(|| hss_field_error(index, "address", "缺少十六进制地址"))?,
                    "variables[].address",
                )?;
                let length = variable
                    .get("length")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| hss_field_error(index, "length", "必须是 1..40 的整数"))?;
                let value_type = parse_hss_raw_type(
                    variable
                        .get("type")
                        .and_then(Value::as_str)
                        .ok_or_else(|| hss_field_error(index, "type", "缺少 raw 类型"))?,
                    index,
                )?;
                let endianness = match variable.get("endianness").and_then(Value::as_str) {
                    Some("little") => HssRawEndianness::Little,
                    Some("big") => HssRawEndianness::Big,
                    _ => {
                        return Err(hss_field_error(index, "endianness", "必须为 little 或 big"));
                    }
                };
                let range = MemoryRange::new(address, u64::from(length))?;
                let allowed_region = readable_ram
                    .iter()
                    .copied()
                    .find(|region| {
                        region.address() <= range.address()
                            && range.end() <= region.address().saturating_add(region.length())
                    })
                    .ok_or_else(|| {
                        hss_field_error(
                            index,
                            "address",
                            "raw 范围必须完整位于 Profile readable RAM",
                        )
                        .with_detail("address", json!(format!("0x{address:X}")))
                        .with_detail("length", json!(length))
                    })?;
                selectors.push(HssSelectorPlan::Raw(HssRawSelector::new(
                    address,
                    value_type,
                    length,
                    endianness,
                    allowed_region,
                )?));
            } else {
                if symbol_context.is_none() {
                    symbol_context = Some(self.load_symbol_planning_context("HSS")?);
                }
                let path = variable
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| hss_field_error(index, "path", "DWARF 选择项缺少 path"))?;
                let selector = VariableSelector::new(path, element_slice(variable)?)?;
                let (symbol_index, _) = symbol_context.as_ref().ok_or_else(|| {
                    JlinkError::new(
                        ErrorCode::InvalidResponse,
                        "DWARF HSS 规划上下文未建立",
                        false,
                    )
                })?;
                selectors.push(HssSelectorPlan::Dwarf(
                    self.symbol_cache.access_plan(symbol_index, &selector)?,
                ));
            }
        }
        let capture_key = arguments
            .get("capture_key")
            .and_then(Value::as_str)
            .unwrap_or("offline-plan");
        let duration_s = required_u32(arguments, "duration_s")?;
        let rate_hz = required_u32(arguments, "rate_hz")?;
        let return_when = match arguments.get("return_when").and_then(Value::as_str) {
            Some("started") | None => HssReturnWhen::Started,
            Some("completed") => HssReturnWhen::Completed,
            _ => {
                return Err(JlinkError::new(
                    ErrorCode::ValueInvalid,
                    "HSS return_when 必须为 started 或 completed",
                    false,
                ));
            }
        };
        let rules = match arguments.get("rules") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    serde_json::from_value::<HssThresholdRule>(item.clone()).map_err(|error| {
                        JlinkError::new(
                            ErrorCode::ValueInvalid,
                            format!("HSS rules[{index}] 结构无效：{error}"),
                            false,
                        )
                        .with_detail("rule_index", json!(index))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => {
                return Err(JlinkError::new(
                    ErrorCode::ValueInvalid,
                    "HSS rules 必须是数组",
                    false,
                ));
            }
        };
        HssStartPlan::new_selectors(
            capture_key,
            duration_s,
            rate_hz,
            return_when,
            selectors,
            rules,
            symbol_context.map(|(_, firmware)| firmware),
        )
    }

    /// Derives the sibling Worker executable and default configuration locations.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::WorkerUnavailable`] when the current executable path
    /// has no parent directory.
    pub fn from_current_process() -> Result<Self, JlinkError> {
        let executable = std::env::current_exe().map_err(|error| {
            JlinkError::new(
                ErrorCode::WorkerUnavailable,
                format!("无法定位 jlink-mcp 可执行文件：{error}"),
                false,
            )
        })?;
        let directory = executable.parent().ok_or_else(|| {
            JlinkError::new(
                ErrorCode::WorkerUnavailable,
                "jlink-mcp 可执行文件没有父目录",
                false,
            )
        })?;
        let paths = ConfigPaths::default();
        let lease_root = paths
            .user
            .parent()
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("leases");
        Ok(Self::new(
            paths,
            directory.join("jlink-worker.exe"),
            lease_root,
        ))
    }

    fn call_target(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        match arguments
            .get("action")
            .and_then(Value::as_str)
            .expect("MCP Schema guarantees target.action")
        {
            "connect" => self.connect(),
            "disconnect" => self.disconnect(),
            "status" => self.status(),
            "validate" => self.validate(arguments),
            "config_get" => self.config_get(),
            "config_set" => self.config_set(arguments),
            _ => unreachable!("target action was validated against the closed catalog"),
        }
    }

    fn connect(&mut self) -> Result<ToolCall, JlinkError> {
        let resolved = self.resolve()?;
        validate_dll_identity(&resolved.jlink)?;
        let target = target_spec(&resolved)?;
        self.ensure_attachment(&resolved)?;
        let result = self
            .attachment
            .as_ref()
            .expect("attachment was established")
            .client
            .connect(&target);
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
        {
            self.attachment = None;
        }
        let status = result?;
        if status.recovery_notifications.is_empty() {
            Ok(ToolCall::success(json!({})))
        } else {
            Ok(ToolCall::success(json!({
                "notices": status.recovery_notifications
            })))
        }
    }

    fn disconnect(&mut self) -> Result<ToolCall, JlinkError> {
        WorkerAttachment::disconnect(&mut self.attachment)?;
        Ok(ToolCall::success(json!({})))
    }

    fn status(&mut self) -> Result<ToolCall, JlinkError> {
        let Some(attachment) = &self.attachment else {
            return Ok(ToolCall::success(json!({
                "connection": "disconnected"
            })));
        };
        let result = attachment.client.status();
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
        {
            self.attachment = None;
        }
        let status = result?;
        let mut result = Map::new();
        result.insert(
            "connection".to_owned(),
            serde_json::to_value(status.connection_state).map_err(serialization_error)?,
        );
        if status.connection_state != ConnectionState::Disconnected {
            result.insert("state_source".to_owned(), json!("session_cache"));
            result.insert(
                "state".to_owned(),
                serde_json::to_value(status.target_state).map_err(serialization_error)?,
            );
        }
        Ok(ToolCall::success(Value::Object(result)))
    }

    fn validate(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let resolved = self.resolve()?;
        validate_dll_identity(&resolved.jlink)?;
        let target = target_spec(&resolved)?;
        let after = arguments
            .get("after")
            .map(|value| match value.as_str() {
                Some("run") => Ok(ValidationAfter::Run),
                Some("halt") => Ok(ValidationAfter::Halt),
                _ => Err(JlinkError::new(
                    ErrorCode::ConfigInvalid,
                    "validate.after 必须是 run 或 halt",
                    false,
                )),
            })
            .transpose()?;
        self.ensure_attachment(&resolved)?;
        let result = self
            .attachment
            .as_ref()
            .expect("attachment was established")
            .client
            .validate(&target, after);
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
        {
            self.attachment = None;
        }
        let report = result?;
        let mut result = serde_json::to_value(report)
            .map_err(serialization_error)?
            .as_object()
            .expect("ValidationReport serializes as an object")
            .clone();
        result.insert(
            "profile_validation".to_owned(),
            json!({
                "device": resolved.profile.device,
                "flash_profile": if resolved.profile.flash_regions.is_empty() { "unknown" } else { "available" },
                "flash_regions": resolved.profile.flash_regions.len(),
                "readable_ram_regions": resolved.profile.readable_ram.len(),
                "loader_ram": if resolved.profile.loader_ram.is_some() { "available" } else { "unknown" },
                "target_identity": resolved.profile.capabilities.target_identity,
                "protection_state": resolved.profile.capabilities.protection_state,
                "reset_reason": resolved.profile.capabilities.reset_reason,
                "uid": resolved.profile.capabilities.uid,
                "blocking_conflicts": resolved.profile.has_blocking_conflict(),
            }),
        );
        Ok(ToolCall::success(Value::Object(result)))
    }

    fn config_get(&self) -> Result<ToolCall, JlinkError> {
        let mut discovery = self.discover();
        let mut inspection =
            inspect_config(&self.session_config, &self.config_paths, &discovery.config)?;
        // Keep explicit selection effective even before the DLL fields are set.
        let explicit = matches!(
            inspection.sources.get("target.device"),
            Some(ConfigSource::Session | ConfigSource::Project)
        );
        downgrade_explicit_device_conflicts(&mut discovery.conflicts, explicit);
        if explicit
            && let Some(selected) = inspection
                .effective
                .get("target.device")
                .and_then(Value::as_str)
            && let Some(found) = discovery
                .config
                .target
                .as_ref()
                .and_then(|t| t.device.as_deref())
            && canonical_device_name(selected) != canonical_device_name(found)
            && !discovery.conflicts.iter().any(|c| {
                c.field == "target.device"
                    && canonical_device_name(&c.rejected) == canonical_device_name(selected)
            })
        {
            discovery.diagnostics.push(DiscoveryDiagnostic {
                code: "configured_device_mismatch".to_owned(),
                source: "target.device".to_owned(),
                detail: format!("已配置的 {selected} 与工程发现的 {found} 不一致，请核对当前构建"),
            });
        }
        if let Some(resolved) = inspection.resolved.as_mut() {
            apply_discovery_profile(resolved, &discovery);
        }
        inspection.refresh_operation_readiness();
        let mut result = serde_json::to_value(&inspection)
            .map_err(serialization_error)?
            .as_object()
            .expect("ConfigInspection serializes as an object")
            .clone();
        result.insert(
            "provenance".to_owned(),
            serde_json::to_value(&discovery.provenance).map_err(serialization_error)?,
        );
        result.insert(
            "conflicts".to_owned(),
            serde_json::to_value(&discovery.conflicts).map_err(serialization_error)?,
        );
        result.insert(
            "diagnostics".to_owned(),
            serde_json::to_value(&discovery.diagnostics).map_err(serialization_error)?,
        );
        if let Some(resolved) = inspection.resolved {
            result.insert(
                "conflicts".to_owned(),
                serde_json::to_value(&resolved.profile.conflicts).map_err(serialization_error)?,
            );
            result.insert(
                "profile".to_owned(),
                serde_json::to_value(resolved.profile).map_err(serialization_error)?,
            );
        }
        Ok(ToolCall::success(Value::Object(result)))
    }

    fn config_set(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let scope = match arguments.get("scope").and_then(Value::as_str) {
            Some("session") => ConfigScope::Session,
            Some("project") => ConfigScope::Project,
            Some("user") => ConfigScope::User,
            _ => unreachable!("MCP Schema guarantees config_set.scope"),
        };
        let patch = config_patch(
            arguments
                .get("values")
                .and_then(Value::as_object)
                .expect("MCP Schema guarantees config_set.values"),
        )?;
        let status = self
            .attachment
            .as_ref()
            .map(|a| a.client.status())
            .transpose()?;
        if let (Some(attached), Some(live)) = (&self.attachment, &status)
            && (live.parent_pid != std::process::id()
                || live.worker_pid != attached.status.worker_pid)
        {
            return Err(JlinkError::new(
                ErrorCode::OperationConflict,
                "Worker 所有权已变化，不能修改配置或断开其他进程的会话",
                false,
            ));
        }
        let state = status
            .as_ref()
            .map_or_else(ConfigSetState::default, |s| ConfigSetState {
                connected: s.connection_state == ConnectionState::Connected,
                capture_active: s.hss_active,
            });
        let connection_update = status.is_some() && crate::config::connection_patch(&patch);
        let previous = status
            .as_ref()
            .filter(|s| {
                connection_update
                    && s.connection_state == ConnectionState::Disconnected
                    && s.dll_loaded
                    && !s.hss_active
            })
            .and_then(|s| {
                self.resolve()
                    .ok()
                    .filter(|config| worker_matches(s, config))
            });
        if scope == ConfigScope::Session {
            apply_session_patch(&mut self.session_config, &patch, state)?;
        } else {
            config_set(&self.config_paths, scope, &patch, state)?;
        }
        if connection_update
            && !previous.as_ref().is_some_and(|before| {
                self.resolve()
                    .is_ok_and(|after| same_worker_config(before, &after))
            })
        {
            WorkerAttachment::disconnect(&mut self.attachment)?;
        }
        Ok(ToolCall::success(json!({})))
    }

    fn resolve(&self) -> Result<ResolvedConfig, JlinkError> {
        let discovery = self.discover();
        let mut resolved = resolve_config_with_session(
            &ConfigFile::default(),
            &self.session_config,
            &self.config_paths,
            &discovery.config,
        )?;
        apply_discovery_profile(&mut resolved, &discovery);
        Ok(resolved)
    }

    fn discover(&self) -> ProjectDiscovery {
        discover_project(
            self.config_paths
                .project
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new(".")),
        )
    }

    fn call_inspect(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        match arguments
            .get("action")
            .and_then(Value::as_str)
            .expect("MCP Schema guarantees inspect.action")
        {
            "symbols" => self.inspect_symbols(arguments),
            "memory" => self.inspect_memory(arguments),
            "variable" => self.inspect_variable(arguments),
            "register" => self.inspect_register(arguments),
            action => Ok(ToolCall::Unavailable(format!(
                "jlink_inspect.{action} 已声明 V1 合同，但将在对应 OpenSpec 阶段接通"
            ))),
        }
    }

    fn call_write(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        match arguments
            .get("action")
            .and_then(Value::as_str)
            .expect("MCP Schema guarantees write.action")
        {
            "memory" => self.write_memory(arguments),
            "variable" => self.write_variable(arguments),
            "register" => self.write_register(arguments),
            action => Ok(ToolCall::Unavailable(format!(
                "jlink_write.{action} 已声明 V1 合同，但将在对应 OpenSpec 阶段接通"
            ))),
        }
    }

    fn call_control(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let request = match arguments
            .get("action")
            .and_then(Value::as_str)
            .expect("MCP Schema guarantees control.action")
        {
            "halt" => ControlRequest::Halt,
            "resume" => ControlRequest::Resume,
            "reset" => ControlRequest::Reset {
                after: match arguments
                    .get("after")
                    .and_then(Value::as_str)
                    .expect("MCP Schema guarantees reset.after")
                {
                    "run" => ControlAfter::Run,
                    "halt" => ControlAfter::Halt,
                    _ => unreachable!("MCP Schema guarantees reset.after"),
                },
            },
            "step" => ControlRequest::Step,
            _ => unreachable!("MCP Schema guarantees control.action"),
        };
        self.execute_control(request)?;
        Ok(ToolCall::success(json!({})))
    }

    fn call_program(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let resolved = self.resolve()?;
        validate_dll_identity(&resolved.jlink)?;
        let target = target_spec(&resolved)?;
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .expect("MCP Schema guarantees program.action");
        let loader_ram = if matches!(action, "flash" | "erase") {
            if resolved.profile.has_blocking_conflict() {
                return Err(JlinkError::new(
                    ErrorCode::ConfigInvalid,
                    "Flash Profile contains an unresolved high-risk conflict",
                    false,
                )
                .with_detail("field", json!("profile.conflicts"))
                .with_detail("conflicts", json!(resolved.profile.conflicts)));
            }
            Some(resolved.profile.loader_ram.ok_or_else(|| {
                JlinkError::new(
                    ErrorCode::ConfigInvalid,
                    "Flash programming requires profile.loader_ram for the no-Flash preflight",
                    false,
                )
                .with_detail("field", json!("profile.loader_ram"))
                .with_detail("rule", json!("required for flash and erase"))
            })?)
        } else {
            None
        };
        let request = match action {
            "flash" => ProgramRequest::Flash {
                image: program_image_path(arguments, &resolved)?,
                symbols_elf: resolved
                    .symbols
                    .elf
                    .as_ref()
                    .map(|field| field.value.clone()),
                base_address: optional_address(arguments, "base_address")?,
                verify: arguments
                    .get("verify")
                    .is_none_or(|value| value.as_bool().expect("Schema boolean")),
                after: program_after(arguments)?,
                loader_ram,
            },
            "erase" => ProgramRequest::Erase {
                range: arguments
                    .get("address")
                    .map(|value| {
                        let address = parse_address(
                            value.as_str().expect("MCP Schema guarantees erase.address"),
                            "address",
                        )?;
                        let length = arguments
                            .get("length")
                            .and_then(Value::as_u64)
                            .expect("MCP Schema pairs erase.address and length");
                        FlashRange::new(address, length)
                    })
                    .transpose()?,
                after: program_after(arguments)?,
                loader_ram,
            },
            "verify" => ProgramRequest::Verify {
                image: program_image_path(arguments, &resolved)?,
                base_address: optional_address(arguments, "base_address")?,
                symbols_elf: resolved
                    .symbols
                    .elf
                    .as_ref()
                    .map(|field| field.value.clone()),
            },
            _ => unreachable!("program action was validated against the closed catalog"),
        };
        self.ensure_attachment(&resolved)?;
        let result = self
            .attachment
            .as_ref()
            .expect("attachment was established")
            .client
            .program(&target, &request);
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
        {
            self.attachment = None;
        }
        result?;
        Ok(ToolCall::success(json!({})))
    }

    fn call_hss(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        match arguments
            .get("action")
            .and_then(Value::as_str)
            .expect("MCP Schema guarantees hss.action")
        {
            "plan" => self.plan_hss(arguments),
            "start" => self.start_hss(arguments),
            "status" => self.status_hss(arguments),
            "query" if arguments.get("cursor").is_some() => self.cursor_hss(arguments),
            "query" if arguments.get("view").and_then(Value::as_str) == Some("overview") => {
                self.overview_hss(arguments)
            }
            "query" if arguments.get("view").and_then(Value::as_str) == Some("changes") => {
                self.changes_hss(arguments)
            }
            "query" if arguments.get("view").and_then(Value::as_str) == Some("window") => {
                self.window_hss(arguments)
            }
            "query" if arguments.get("view").and_then(Value::as_str) == Some("around_event") => {
                self.around_event_hss(arguments)
            }
            action => Ok(ToolCall::Unavailable(format!(
                "jlink_hss.{action} 已声明 V1 合同，但将在对应 OpenSpec 阶段接通"
            ))),
        }
    }

    fn plan_hss(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let plan = self.prepare_hss_start(arguments)?;
        Ok(ToolCall::success(hss_plan_result(&plan)?))
    }

    fn start_hss(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let plan = self.prepare_hss_start(arguments)?;
        let resolved = self.resolve()?;
        validate_dll_identity(&resolved.jlink)?;
        let target = target_spec(&resolved)?;
        self.ensure_attachment(&resolved)?;
        let client = self
            .attachment
            .as_ref()
            .expect("attachment was established")
            .client
            .clone();
        let result = client.start_hss(&target, &plan, resolved.capture.max_bytes.value);
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
        {
            self.attachment = None;
        }
        let mut snapshot = result?;
        if plan.return_when() == HssReturnWhen::Completed {
            while matches!(
                snapshot.state,
                HssRunState::Starting | HssRunState::Running | HssRunState::Stopping
            ) {
                thread::sleep(Duration::from_millis(10));
                let status = client.hss_status(&snapshot.capture_id);
                if status
                    .as_ref()
                    .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
                {
                    self.attachment = None;
                }
                snapshot = status?;
            }
        }
        if snapshot.state == HssRunState::Completed {
            let result = self.completed_overview(snapshot.capture_id.as_str())?;
            let mut result = serde_json::to_value(result)
                .map_err(serialization_error)?
                .as_object()
                .expect("CaptureOverview serializes as an object")
                .clone();
            result.insert("state".to_owned(), json!(snapshot.state));
            result.insert("elapsed_us".to_owned(), json!(snapshot.elapsed_us));
            Ok(ToolCall::with_raw_capture(
                Value::Object(result),
                snapshot.capture_id.as_str(),
            ))
        } else {
            Ok(ToolCall::success(hss_start_result(&snapshot)))
        }
    }

    fn status_hss(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let resolved = self.resolve()?;
        validate_dll_identity(&resolved.jlink)?;
        self.ensure_attachment(&resolved)?;
        let mut result = self.read_hss_status(arguments);
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
        {
            self.attachment = None;
            self.ensure_attachment(&resolved)?;
            result = self.read_hss_status(arguments);
        }
        let snapshot = result?;
        let structured = hss_status_result(&snapshot)?;
        if snapshot.state == HssRunState::Completed {
            Ok(ToolCall::with_raw_capture(
                structured,
                snapshot.capture_id.as_str(),
            ))
        } else {
            Ok(ToolCall::success(structured))
        }
    }

    fn overview_hss(&self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let snapshot = self.completed_snapshot(arguments)?;
        let capture_id = snapshot.capture_id().to_owned();
        let result = overview(&snapshot)?;
        let mut result = serde_json::to_value(result).map_err(serialization_error)?;
        if snapshot.status().state != HssRunState::Completed {
            result["capture_state"] = json!(snapshot.status().state);
            result["data_integrity"] = json!(snapshot.status().integrity);
        }
        Ok(ToolCall::with_raw_capture(result, &capture_id))
    }

    fn changes_hss(&self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let snapshot = self.completed_snapshot(arguments)?;
        Self::changes_hss_page(arguments, &snapshot, 0, &[])
    }

    fn changes_hss_page(
        arguments: &Value,
        snapshot: &CaptureSnapshot,
        offset: usize,
        emitted_series: &[String],
    ) -> Result<ToolCall, JlinkError> {
        let series = hss_series(arguments, "changes");
        let rules = arguments
            .get("rules")
            .map(|value| {
                value
                    .as_array()
                    .expect("changes.rules passed MCP Schema")
                    .iter()
                    .cloned()
                    .map(|rule| {
                        serde_json::from_value::<HssThresholdRule>(rule).map_err(|error| {
                            JlinkError::new(
                                ErrorCode::ValueInvalid,
                                format!("changes.rules 结构无效：{error}"),
                                false,
                            )
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let limit =
            arguments
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(Ok(200_usize), |value| {
                    usize::try_from(value).map_err(|_| {
                        JlinkError::new(ErrorCode::ValueInvalid, "changes.limit 超出 usize", false)
                    })
                })?;
        let query = CaptureChangesQuery::new(
            series,
            arguments.get("from_us").and_then(Value::as_u64),
            arguments.get("to_us").and_then(Value::as_u64),
            rules,
            limit,
        )?
        .with_offset(offset);
        let result = changes(snapshot, &query)?;
        let row_count = result.changes.len().saturating_add(result.matches.len());
        let page_bounds = result
            .changes
            .iter()
            .map(|item| (item.after_us, item.observed_by_us))
            .chain(
                result
                    .matches
                    .iter()
                    .map(|item| (item.after_us, item.observed_by_us)),
            )
            .reduce(merge_sample_bounds)
            .unwrap_or_else(|| requested_sample_bounds(arguments, snapshot));
        let events = page_events(snapshot, page_bounds.0, page_bounds.1);
        let relations = events
            .iter()
            .flat_map(|event| {
                event_change_relations(
                    event,
                    &result.changes,
                    snapshot.status().quality.clock.mapping_error_us,
                )
            })
            .collect::<Vec<_>>();
        let truncated = result.truncated;
        let mut structured = serde_json::to_value(result)
            .map_err(serialization_error)?
            .as_object()
            .expect("CaptureChanges serializes as an object")
            .clone();
        structured.insert("events".to_owned(), json!(events));
        structured.insert("relations".to_owned(), json!(relations));
        Self::finish_cursor_page(CursorPageContext {
            snapshot,
            arguments,
            ordering: "changes:source-record:exact-before-rule-id-path:v1",
            offset,
            row_count,
            truncated,
            emitted_series,
            structured,
        })
    }

    fn window_hss(&self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let snapshot = self.completed_snapshot(arguments)?;
        Self::window_hss_page(arguments, &snapshot, 0, &[])
    }

    fn window_hss_page(
        arguments: &Value,
        snapshot: &CaptureSnapshot,
        offset: usize,
        emitted_series: &[String],
    ) -> Result<ToolCall, JlinkError> {
        let (query, mode) = parse_window_query(arguments, offset)?;
        let result = window(snapshot, &query)?;
        let (row_count, truncated, page_bounds) = match &result {
            CaptureWindow::Rows(rows) => (
                rows.time_us.len(),
                rows.truncated,
                rows.time_us
                    .first()
                    .zip(rows.time_us.last())
                    .map(|(first, last)| {
                        (
                            *first,
                            last.saturating_add(u64::from(
                                snapshot.status().quality.clock.source_resolution_us,
                            )),
                        )
                    }),
            ),
            CaptureWindow::Buckets(buckets) => (
                buckets.buckets.len(),
                buckets.truncated,
                buckets
                    .buckets
                    .first()
                    .zip(buckets.buckets.last())
                    .map(|(first, last)| (first.from_us, last.to_us)),
            ),
        };
        let ordering = match mode {
            CaptureWindowMode::Raw => "window:raw:source-record:v1",
            CaptureWindowMode::Transitions => "window:transitions:source-record:v1",
            CaptureWindowMode::MinMax { .. } => "window:min-max:fixed-bucket:v1",
            CaptureWindowMode::FirstLast { .. } => "window:first-last:fixed-bucket:v1",
        };
        let mut structured = serde_json::to_value(result)
            .map_err(serialization_error)?
            .as_object()
            .expect("CaptureWindow serializes as an object")
            .clone();
        let page_bounds =
            page_bounds.unwrap_or_else(|| requested_sample_bounds(arguments, snapshot));
        structured.insert(
            "quality".to_owned(),
            json!(page_quality(snapshot, page_bounds.0, page_bounds.1)),
        );
        Self::finish_cursor_page(CursorPageContext {
            snapshot,
            arguments,
            ordering,
            offset,
            row_count,
            truncated,
            emitted_series,
            structured,
        })
    }

    fn around_event_hss(&self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let snapshot = self.completed_snapshot(arguments)?;
        Self::around_event_hss_page(arguments, &snapshot, 0, &[])
    }

    fn around_event_hss_page(
        arguments: &Value,
        snapshot: &CaptureSnapshot,
        offset: usize,
        emitted_series: &[String],
    ) -> Result<ToolCall, JlinkError> {
        let limit =
            arguments
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(Ok(200_usize), |value| {
                    usize::try_from(value).map_err(|_| {
                        JlinkError::new(
                            ErrorCode::ValueInvalid,
                            "around_event.limit 超出 usize",
                            false,
                        )
                    })
                })?;
        let result = around_event_page(
            snapshot,
            arguments["event_id"]
                .as_str()
                .expect("around_event.event_id passed MCP Schema"),
            arguments["before_us"]
                .as_u64()
                .expect("around_event.before_us passed MCP Schema"),
            arguments["after_us"]
                .as_u64()
                .expect("around_event.after_us passed MCP Schema"),
            hss_series(arguments, "around_event"),
            limit,
            offset,
        )?;
        let row_count = result.changes.len();
        let truncated = result.truncated;
        let structured = serde_json::to_value(result)
            .map_err(serialization_error)?
            .as_object()
            .expect("CaptureAroundEvent serializes as an object")
            .clone();
        Self::finish_cursor_page(CursorPageContext {
            snapshot,
            arguments,
            ordering: "around-event:changes:source-record:v1",
            offset,
            row_count,
            truncated,
            emitted_series,
            structured,
        })
    }

    fn cursor_hss(&self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let cursor = decode_cursor(
            arguments["cursor"]
                .as_str()
                .expect("cursor passed MCP Schema"),
        )?;
        let identity = json!({ "capture_id": cursor.capture_id() });
        let snapshot = self.completed_snapshot(&identity).map_err(|error| {
            if error.code == ErrorCode::ValueInvalid {
                JlinkError::new(
                    ErrorCode::CursorExpired,
                    "游标绑定的不可变 capture 资源已不存在",
                    false,
                )
                .with_detail("capture_id", json!(cursor.capture_id()))
            } else {
                error
            }
        })?;
        cursor.validate_snapshot(&snapshot)?;
        match (
            arguments.get("capture_id").and_then(Value::as_str),
            arguments.get("capture_key").and_then(Value::as_str),
        ) {
            (Some(capture_id), None) if capture_id == cursor.capture_id() => {}
            (None, Some(_)) => {
                let requested = self
                    .completed_snapshot(arguments)
                    .map_err(|_| cursor_invalid("游标与请求的 capture_key 不匹配"))?;
                if requested.capture_id() != cursor.capture_id() {
                    return Err(cursor_invalid("游标与请求的 capture_key 不匹配"));
                }
            }
            _ => return Err(cursor_invalid("游标与请求的 capture 身份不匹配")),
        }
        let query = cursor.query();
        if query.get("action").and_then(Value::as_str) != Some("query")
            || query.get("capture_id").and_then(Value::as_str) != Some(cursor.capture_id())
            || query.get("cursor").is_some()
        {
            return Err(cursor_invalid("游标中的查询身份无效"));
        }
        let ordering = cursor_query_ordering(query)?;
        if ordering != cursor.ordering() {
            return Err(cursor_invalid("游标中的查询排序身份不匹配"));
        }
        let offset = usize::try_from(cursor.position())
            .map_err(|_| cursor_invalid("游标位置超出平台 usize"))?;
        match query.get("view").and_then(Value::as_str) {
            Some("changes") => {
                Self::changes_hss_page(query, &snapshot, offset, cursor.emitted_series())
            }
            Some("window") => {
                Self::window_hss_page(query, &snapshot, offset, cursor.emitted_series())
            }
            Some("around_event") => {
                Self::around_event_hss_page(query, &snapshot, offset, cursor.emitted_series())
            }
            _ => Err(cursor_invalid("游标引用了不支持分页的查询视图")),
        }
    }

    fn finish_cursor_page(mut page: CursorPageContext<'_>) -> Result<ToolCall, JlinkError> {
        if page.snapshot.status().state != HssRunState::Completed {
            page.structured.insert(
                "capture_state".to_owned(),
                json!(page.snapshot.status().state),
            );
            page.structured.insert(
                "data_integrity".to_owned(),
                json!(page.snapshot.status().integrity),
            );
        }
        let mut all_series = page.emitted_series.to_vec();
        if let Some(dictionary) = page
            .structured
            .get_mut("dictionary")
            .and_then(Value::as_object_mut)
        {
            let page_series = dictionary.keys().cloned().collect::<Vec<_>>();
            dictionary.retain(|series, _| !page.emitted_series.contains(series));
            all_series.extend(page_series);
            all_series.sort();
            all_series.dedup();
        }
        if page.truncated {
            if page.row_count == 0 {
                return Err(cursor_invalid("截断页没有可推进的确定性结果"));
            }
            let next_position = page
                .offset
                .checked_add(page.row_count)
                .ok_or_else(|| cursor_invalid("游标位置溢出"))?;
            let mut normalized = page
                .arguments
                .as_object()
                .expect("validated query arguments are an object")
                .clone();
            normalized.remove("capture_key");
            normalized.remove("cursor");
            normalized.insert("capture_id".to_owned(), json!(page.snapshot.capture_id()));
            let next_cursor = encode_cursor(
                page.snapshot,
                &Value::Object(normalized),
                page.ordering,
                u64::try_from(next_position)
                    .map_err(|_| cursor_invalid("游标位置无法表示为 u64"))?,
                &all_series,
            )?;
            page.structured
                .insert("next_cursor".to_owned(), json!(next_cursor));
        }
        Ok(ToolCall::success(Value::Object(page.structured)))
    }

    fn completed_overview(
        &self,
        capture_id: &str,
    ) -> Result<jlink_capture::CaptureOverview, JlinkError> {
        let arguments = json!({ "capture_id": capture_id });
        overview(&self.completed_snapshot(&arguments)?)
    }

    fn completed_snapshot(&self, arguments: &Value) -> Result<CaptureSnapshot, JlinkError> {
        let identity = (
            arguments.get("capture_id").and_then(Value::as_str),
            arguments.get("capture_key").and_then(Value::as_str),
        );
        if !matches!(identity, (Some(_), None) | (None, Some(_))) {
            return Err(JlinkError::new(
                ErrorCode::ValueInvalid,
                "HSS 查询必须且只能提供 capture_id 或 capture_key",
                false,
            ));
        }
        if let Some(snapshot) = find_partitioned_snapshot(&self.capture_root, identity)? {
            return Ok(snapshot);
        }
        let legacy_root = self.lease_root.join("captures");
        if legacy_root != self.capture_root
            && let Some(snapshot) = find_partitioned_snapshot(&legacy_root, identity)?
        {
            return Ok(snapshot);
        }
        Err(capture_not_found(arguments))
    }

    fn read_capture_resource(&self, uri: &str) -> Result<ToolCall, JlinkError> {
        let capture_id = capture_id_from_resource_uri(uri)?;
        let snapshot = self.completed_snapshot(&json!({ "capture_id": capture_id }))?;
        let resource = snapshot.read_verified_resource()?;
        Ok(ToolCall::raw_capture_resource(capture_id, &resource))
    }

    fn read_hss_status(&self, arguments: &Value) -> Result<HssRunSnapshot, JlinkError> {
        let client = &self
            .attachment
            .as_ref()
            .expect("attachment was established")
            .client;
        match (
            arguments.get("capture_id").and_then(Value::as_str),
            arguments.get("capture_key").and_then(Value::as_str),
        ) {
            (Some(capture_id), None) => client.hss_status(capture_id),
            (None, Some(capture_key)) => client.hss_status_by_key(capture_key),
            _ => Err(JlinkError::new(
                ErrorCode::ValueInvalid,
                "jlink_hss.status 必须且只能提供 capture_id 或 capture_key",
                false,
            )),
        }
    }

    fn inspect_symbols(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let config = crate::config::offline_config(
            &self.session_config,
            &self.config_paths,
            &self.discover().config,
        )?;
        let elf_path = config
            .symbols
            .and_then(|symbols| symbols.elf)
            .ok_or_else(|| {
                JlinkError::new(
                    ErrorCode::ConfigInvalid,
                    "symbols.elf 未配置，无法建立 DWARF 索引",
                    false,
                )
            })?;
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .expect("MCP Schema guarantees symbols.query");
        let limit =
            arguments
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(Ok(20_usize), |value| {
                    usize::try_from(value).map_err(|_| {
                        JlinkError::new(
                            ErrorCode::ValueInvalid,
                            "symbols.limit 超出平台 usize 范围",
                            false,
                        )
                    })
                })?;
        let index = self.symbol_cache.load_path(&elf_path)?;
        let symbols = index.search(query, limit)?;
        Ok(ToolCall::success(json!({ "symbols": symbols })))
    }

    fn inspect_memory(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let address = parse_address(
            arguments
                .get("address")
                .and_then(Value::as_str)
                .expect("MCP Schema guarantees memory.address"),
            "address",
        )?;
        let length = arguments
            .get("length")
            .and_then(Value::as_u64)
            .expect("MCP Schema guarantees memory.length");
        let request = DebugRequest::ReadMemory {
            range: MemoryRange::raw(address, length)?,
        };
        match self.execute_debug(&request)? {
            DebugResult::Memory { data } => Ok(ToolCall::success(json!({
                "data": encode_hex(&data)
            }))),
            DebugResult::Variable { .. } | DebugResult::Register { .. } | DebugResult::Written => {
                Err(debug_response_error(
                    "Worker 对内存读取返回了错误的结果类型",
                ))
            }
        }
    }

    fn inspect_variable(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let (plan, firmware) = self.variable_plan(arguments, false)?;
        let mut identity = match firmware.identity_block() {
            Some(block) => json!({
                "strength": "strong",
                "elf_sha256": firmware.elf_sha256(),
                "address": format!("0x{:X}", block.address()),
                "length": block.bytes().len(),
                "format_version": block.format_version(),
                "build_id": block.build_id()
            }),
            None => json!({
                "strength": "weak",
                "elf_sha256": firmware.elf_sha256(),
                "warning": "符号 ELF 缺少 __jlink_mcp_identity；DWARF 变量只读继续，但未证明目标固件与 ELF 一致"
            }),
        };
        match self.execute_debug(&DebugRequest::ReadVariable { plan, firmware })? {
            DebugResult::Variable {
                value,
                firmware_verified,
            } => {
                if firmware_verified && identity["strength"] == "weak" {
                    identity = json!({
                        "strength": "strong",
                        "elf_sha256": identity["elf_sha256"],
                        "source": "verified_image"
                    });
                }
                Ok(ToolCall::success(
                    json!({"value": value, "firmware_identity": identity}),
                ))
            }
            DebugResult::Memory { .. } | DebugResult::Register { .. } | DebugResult::Written => {
                Err(debug_response_error(
                    "Worker 对变量读取返回了错误的结果类型",
                ))
            }
        }
    }

    fn inspect_register(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let register = CoreRegister::from_canonical(
            arguments
                .get("name")
                .and_then(Value::as_str)
                .expect("MCP Schema guarantees register.name"),
        )?;
        match self.execute_debug(&DebugRequest::ReadRegister { register })? {
            DebugResult::Register { value } => Ok(ToolCall::success(json!({
                "value": format!("0x{value:08X}")
            }))),
            DebugResult::Memory { .. } | DebugResult::Variable { .. } | DebugResult::Written => {
                Err(debug_response_error(
                    "Worker 对寄存器读取返回了错误的结果类型",
                ))
            }
        }
    }

    fn write_memory(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let address = parse_address(
            arguments
                .get("address")
                .and_then(Value::as_str)
                .expect("MCP Schema guarantees memory.address"),
            "address",
        )?;
        let data = decode_hex(
            arguments
                .get("data")
                .and_then(Value::as_str)
                .expect("MCP Schema guarantees memory.data"),
        )?;
        let request = DebugRequest::WriteMemory {
            address,
            data,
            verify: write_verify(arguments)?,
        };
        expect_written(&self.execute_debug(&request)?)
    }

    fn write_variable(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let (plan, firmware) = self.variable_plan(arguments, true)?;
        let request = DebugRequest::WriteVariable {
            plan,
            firmware,
            value: arguments
                .get("value")
                .expect("MCP Schema guarantees variable.value")
                .clone(),
            verify: write_verify(arguments)?,
        };
        expect_written(&self.execute_debug(&request)?)
    }

    fn write_register(&mut self, arguments: &Value) -> Result<ToolCall, JlinkError> {
        let register = CoreRegister::from_canonical(
            arguments
                .get("name")
                .and_then(Value::as_str)
                .expect("MCP Schema guarantees register.name"),
        )?;
        let parsed = parse_address(
            arguments
                .get("value")
                .and_then(Value::as_str)
                .expect("MCP Schema guarantees register.value"),
            "value",
        )?;
        let value = u32::try_from(parsed).map_err(|_| {
            JlinkError::new(
                ErrorCode::ValueInvalid,
                "核心寄存器 value 必须是 32 位十六进制值",
                false,
            )
        })?;
        let request = DebugRequest::WriteRegister { register, value };
        request.validate()?;
        expect_written(&self.execute_debug(&request)?)
    }

    fn variable_plan(
        &mut self,
        arguments: &Value,
        write: bool,
    ) -> Result<(AccessPlan, FirmwareIdentityPlan), JlinkError> {
        let (index, firmware) = self.load_symbol_planning_context("变量操作")?;
        let path = arguments
            .get("path")
            .and_then(Value::as_str)
            .expect("MCP Schema guarantees variable.path");
        let selector = VariableSelector::new(path, element_slice(arguments)?)?;
        let plan = if write {
            index.write_plan(&selector)?
        } else {
            self.symbol_cache.access_plan(&index, &selector)?
        };
        Ok((plan, firmware))
    }

    fn load_symbol_planning_context(
        &mut self,
        operation: &str,
    ) -> Result<(Arc<SymbolIndex>, FirmwareIdentityPlan), JlinkError> {
        let config = crate::config::offline_config(
            &self.session_config,
            &self.config_paths,
            &self.discover().config,
        )?;
        let elf_path = config
            .symbols
            .and_then(|symbols| symbols.elf)
            .ok_or_else(|| {
                JlinkError::new(
                    ErrorCode::ConfigInvalid,
                    format!("symbols.elf 未配置，无法执行{operation}"),
                    false,
                )
            })?;
        let data = fs::read(&elf_path).map_err(|error| {
            JlinkError::new(
                ErrorCode::ValueInvalid,
                format!("无法读取符号 ELF {}：{error}", elf_path.display()),
                false,
            )
        })?;
        let file_name = elf_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                JlinkError::new(
                    ErrorCode::ValueInvalid,
                    "symbols.elf 文件名必须是有效 Unicode",
                    false,
                )
            })?;
        let firmware = FirmwareImage::parse(file_name, &data, None)?.symbol_identity_plan()?;
        let index = self.symbol_cache.load_bytes(&data)?;
        Ok((index, firmware))
    }

    fn execute_debug(&mut self, request: &DebugRequest) -> Result<DebugResult, JlinkError> {
        let resolved = self.resolve()?;
        validate_dll_identity(&resolved.jlink)?;
        let target = target_spec(&resolved)?;
        self.ensure_attachment(&resolved)?;
        let result = self
            .attachment
            .as_ref()
            .expect("attachment was established")
            .client
            .debug(&target, request);
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
        {
            self.attachment = None;
        }
        result
    }

    fn execute_control(&mut self, request: ControlRequest) -> Result<(), JlinkError> {
        let resolved = self.resolve()?;
        validate_dll_identity(&resolved.jlink)?;
        let target = target_spec(&resolved)?;
        self.ensure_attachment(&resolved)?;
        let result = self
            .attachment
            .as_ref()
            .expect("attachment was established")
            .client
            .control(&target, request);
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::WorkerUnavailable)
        {
            self.attachment = None;
        }
        result
    }

    fn ensure_attachment(&mut self, resolved: &ResolvedConfig) -> Result<(), JlinkError> {
        if let Some(attachment) = &self.attachment {
            if worker_matches(&attachment.status, resolved) {
                return Ok(());
            }
            return Err(JlinkError::new(
                ErrorCode::OperationConflict,
                "活动 Worker 的探针或 DLL 与当前配置不同，请先断开旧会话",
                false,
            ));
        }
        let probe = resolved.probe.serial.as_ref().ok_or_else(|| {
            JlinkError::new(
                ErrorCode::ConfigInvalid,
                "检测到的探针无法唯一确定，请配置 probe.serial",
                false,
            )
        })?;
        let launch = WorkerLaunchSpec {
            executable: self.worker_executable.clone(),
            lease_root: self.lease_root.clone(),
            capture_root: self.capture_root.clone(),
            probe_identity: probe.value.to_string(),
            dll_path: resolved.jlink.dll_path.value.clone(),
            dll_sha256: resolved.jlink.sha256.value.clone(),
        };
        self.attachment = Some(attach_or_spawn(&launch)?);
        Ok(())
    }
}

fn worker_matches(status: &WorkerStatus, config: &ResolvedConfig) -> bool {
    config.probe.serial.as_ref().is_some_and(|serial| {
        probe_identity_hash(&serial.value.to_string())
            .is_ok_and(|hash| hash == status.probe_identity_hash)
    }) && status
        .dll_sha256
        .eq_ignore_ascii_case(&config.jlink.sha256.value)
}

// Interface, clock and profile are passed with each request. The DLL and
// probe lease belong to the process, and a chip change needs fresh adapters.
fn same_worker_config(before: &ResolvedConfig, after: &ResolvedConfig) -> bool {
    before
        .probe
        .serial
        .as_ref()
        .zip(after.probe.serial.as_ref())
        .is_some_and(|(a, b)| a.value == b.value)
        && before
            .target
            .device
            .value
            .eq_ignore_ascii_case(&after.target.device.value)
        && before.jlink.dll_path.value == after.jlink.dll_path.value
        && before.jlink.version.value == after.jlink.version.value
        && before
            .jlink
            .sha256
            .value
            .eq_ignore_ascii_case(&after.jlink.sha256.value)
}

fn project_capture_root(project_config: &Path) -> PathBuf {
    project_config
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(".jlink-mcp")
        .join("captures")
}

fn apply_discovery_profile(config: &mut ResolvedConfig, discovery: &ProjectDiscovery) {
    let selected = canonical_device_name(&config.target.device.value);
    config.profile.aliases = discovery
        .provenance
        .iter()
        .filter(|value| {
            value.field == "target.device"
                && canonical_device_name(&value.value) == selected
                && value.value != config.target.device.value
        })
        .map(|value| value.value.clone())
        .collect();
    config.profile.aliases.sort();
    config.profile.aliases.dedup();
    config.profile.conflicts.clone_from(&discovery.conflicts);
    let explicit_device = matches!(
        config.target.device.source,
        ConfigSource::Request | ConfigSource::Session | ConfigSource::Project
    );
    downgrade_explicit_device_conflicts(&mut config.profile.conflicts, explicit_device);

    let discovered_profile = config.profile.sources.iter().any(|source| {
        source.kind == ProfileSourceKind::ProjectNative && source.locator == "discovered"
    });
    if discovered_profile {
        let sources = discovered_profile_sources(discovery);
        if !sources.is_empty() {
            config.profile.sources = sources;
        }
    }
}

fn discovered_profile_sources(discovery: &ProjectDiscovery) -> Vec<ProfileSource> {
    let mut sources = Vec::<ProfileSource>::new();
    for value in discovery
        .provenance
        .iter()
        .filter(|value| value.field.starts_with("profile."))
    {
        let kind = if value.adapter.starts_with("segger-") {
            ProfileSourceKind::Segger
        } else {
            ProfileSourceKind::ProjectNative
        };
        if !sources
            .iter()
            .any(|source| source.kind == kind && source.locator == value.source)
        {
            sources.push(ProfileSource {
                kind,
                locator: value.source.clone(),
            });
        }
    }
    sources
}

fn downgrade_explicit_device_conflicts(conflicts: &mut [ProfileConflict], explicit_device: bool) {
    if !explicit_device {
        return;
    }
    for conflict in conflicts
        .iter_mut()
        .filter(|conflict| conflict.field == "target.device")
    {
        conflict.severity = ProfileConflictSeverity::Trace;
    }
}

#[cfg(test)]
mod discovery_profile_tests {
    use jlink_domain::{ProfileConflict, ProfileConflictSeverity, ProfileSourceKind};

    use super::{discovered_profile_sources, downgrade_explicit_device_conflicts};
    use crate::discovery::{DiscoveryValue, ProjectDiscovery};

    #[test]
    fn explicit_device_resolves_only_device_conflicts() {
        let mut conflicts = vec![
            ProfileConflict {
                field: "target.device".to_owned(),
                severity: ProfileConflictSeverity::Blocking,
                selected: "Z20K146M".to_owned(),
                rejected: "Z20K146MC".to_owned(),
                sources: vec!["app.xcl".to_owned(), "app.jlink".to_owned()],
            },
            ProfileConflict {
                field: "profile.loader_ram".to_owned(),
                severity: ProfileConflictSeverity::Blocking,
                selected: "0x20000000:4096".to_owned(),
                rejected: "0x20001000:4096".to_owned(),
                sources: vec!["one.board".to_owned(), "two.jflash".to_owned()],
            },
        ];

        downgrade_explicit_device_conflicts(&mut conflicts, true);

        assert_eq!(conflicts[0].severity, ProfileConflictSeverity::Trace);
        assert_eq!(conflicts[1].severity, ProfileConflictSeverity::Blocking);
    }

    #[test]
    fn discovered_profile_sources_keep_exact_files_and_adapter_kind() {
        let discovery = ProjectDiscovery {
            provenance: vec![
                DiscoveryValue {
                    field: "profile.flash_regions".to_owned(),
                    value: "0x0:65536".to_owned(),
                    source: "device.board".to_owned(),
                    adapter: "iar-board".to_owned(),
                },
                DiscoveryValue {
                    field: "profile.loader_ram".to_owned(),
                    value: "0x20000000:4096".to_owned(),
                    source: "device.jflash".to_owned(),
                    adapter: "segger-jflash".to_owned(),
                },
            ],
            ..ProjectDiscovery::default()
        };

        let sources = discovered_profile_sources(&discovery);

        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].kind, ProfileSourceKind::ProjectNative);
        assert_eq!(sources[0].locator, "device.board");
        assert_eq!(sources[1].kind, ProfileSourceKind::Segger);
        assert_eq!(sources[1].locator, "device.jflash");
    }
}

fn find_partitioned_snapshot(
    root: &Path,
    identity: (Option<&str>, Option<&str>),
) -> Result<Option<CaptureSnapshot>, JlinkError> {
    if !root.exists() {
        return Ok(None);
    }
    let mut roots = vec![root.to_path_buf()];
    for entry in fs::read_dir(root)
        .map_err(|e| JlinkError::new(ErrorCode::ValueInvalid, e.to_string(), false))?
    {
        let entry =
            entry.map_err(|e| JlinkError::new(ErrorCode::ValueInvalid, e.to_string(), false))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) && entry.path().is_dir()
        {
            roots.push(entry.path());
        }
    }
    let mut found = None;
    for partition in roots {
        if let Some(snapshot) = find_completed_snapshot(&partition, identity)?
            && found.replace(snapshot).is_some()
        {
            return Err(JlinkError::new(
                ErrorCode::CaptureKeyConflict,
                "Capture identity occurs in multiple probe partitions",
                false,
            ));
        }
    }
    Ok(found)
}

fn find_completed_snapshot(
    root: &Path,
    identity: (Option<&str>, Option<&str>),
) -> Result<Option<CaptureSnapshot>, JlinkError> {
    let Some(store) = CaptureStore::open_existing(root)? else {
        return Ok(None);
    };
    match identity {
        (Some(capture_id), None) => store.find_snapshot(capture_id),
        (None, Some(capture_key)) => store.find_snapshot_by_key(capture_key),
        _ => unreachable!("capture identity was validated before store lookup"),
    }
}

impl ToolDispatcher for Runtime {
    fn call(&mut self, name: &str, arguments: &Value) -> ToolCall {
        match name {
            "jlink_target" => self.call_target(arguments).unwrap_or_else(ToolCall::Error),
            "jlink_program" => self.call_program(arguments).unwrap_or_else(ToolCall::Error),
            "jlink_inspect" => self.call_inspect(arguments).unwrap_or_else(ToolCall::Error),
            "jlink_write" => self.call_write(arguments).unwrap_or_else(ToolCall::Error),
            "jlink_control" => self.call_control(arguments).unwrap_or_else(ToolCall::Error),
            "jlink_hss" => self.call_hss(arguments).unwrap_or_else(ToolCall::Error),
            _ => ToolCall::Unavailable(format!(
                "工具 {name} 已声明 V1 合同，但其 action 将在对应 OpenSpec 阶段接通"
            )),
        }
    }

    fn read_resource(&mut self, uri: &str) -> ToolCall {
        self.read_capture_resource(uri)
            .unwrap_or_else(ToolCall::Error)
    }
}

fn hss_start_result(snapshot: &HssRunSnapshot) -> Value {
    let mut result = serde_json::Map::from_iter([
        ("capture_id".to_owned(), json!(snapshot.capture_id)),
        (
            "state".to_owned(),
            serde_json::to_value(snapshot.state).expect("HssRunState is serializable"),
        ),
    ]);
    if snapshot.state == HssRunState::Running {
        // Admission and first complete record are distinct. Recovered starts
        // expose the current count without polling or repeating native Start.
        result.insert(
            "complete_records".to_owned(),
            json!(snapshot.complete_records),
        );
    } else if snapshot.state == HssRunState::Completed {
        result.insert("elapsed_us".to_owned(), json!(snapshot.elapsed_us));
        let mut quality = serde_json::to_value(&snapshot.quality)
            .expect("HssQualitySummary is serializable")
            .as_object()
            .expect("HssQualitySummary serializes as an object")
            .clone();
        quality.insert("integrity".to_owned(), json!(snapshot.integrity));
        result.insert("quality".to_owned(), Value::Object(quality));
    } else if snapshot.state == HssRunState::Failed {
        if let Some(code) = snapshot.failure_code {
            result.insert("failure_code".to_owned(), json!(code.as_str()));
        }
        result.insert(
            "partial_available".to_owned(),
            json!(snapshot.partial_available),
        );
    } else if snapshot.state == HssRunState::Aborted {
        if let Some(reason) = &snapshot.reason {
            result.insert("reason".to_owned(), json!(reason));
        }
        if let Some(recoverable) = snapshot.recoverable {
            result.insert("recoverable".to_owned(), json!(recoverable));
        }
        result.insert(
            "partial_available".to_owned(),
            json!(snapshot.partial_available),
        );
    }
    Value::Object(result)
}

fn hss_plan_result(plan: &HssStartPlan) -> Result<Value, JlinkError> {
    let variables = plan
        .variables()
        .iter()
        .map(|variable| {
            let mut value = Map::from_iter([
                ("evidence".to_owned(), json!(variable.evidence_kind())),
                ("series".to_owned(), json!(variable.series_label())),
                (
                    "address".to_owned(),
                    json!(format!("0x{:X}", variable.address())),
                ),
                ("byte_length".to_owned(), json!(variable.byte_size())),
                ("sample_offset".to_owned(), json!(variable.sample_offset())),
            ]);
            let leaf_fields = if variable.evidence_kind() == HssEvidenceKind::Dwarf {
                let access = variable
                    .access_plan()
                    .expect("validated DWARF selector has an access plan");
                let mut fields = Vec::new();
                collect_hss_leaf_fields(
                    access.layout(),
                    access.selector().path(),
                    0,
                    access
                        .selector()
                        .slice()
                        .map(jlink_domain::ElementSlice::start),
                    &mut fields,
                )?;
                fields
            } else {
                let raw = variable
                    .raw_selector()
                    .expect("raw evidence has selector metadata");
                value.insert("type".to_owned(), json!(raw.value_type().as_str()));
                value.insert("endianness".to_owned(), json!(raw.endianness().as_str()));
                value.insert(
                    "allowed_region".to_owned(),
                    serde_json::to_value(raw.allowed_region()).map_err(serialization_error)?,
                );
                vec![json!({
                    "path": raw.series(),
                    "byte_offset": 0,
                    "byte_length": raw.length(),
                    "type": raw.value_type().as_str()
                })]
            };
            value.insert("leaf_fields".to_owned(), Value::Array(leaf_fields));
            Ok(Value::Object(value))
        })
        .collect::<Result<Vec<_>, JlinkError>>()?;
    let expected_samples = u64::from(plan.duration_s()) * u64::from(plan.rate_hz());
    let frame = plan.frame_layout();
    let estimated_storage_bytes = expected_samples.saturating_mul(u64::from(frame.record_bytes()));
    Ok(json!({
        "duration_s": plan.duration_s(),
        "rate_hz": plan.rate_hz(),
        "expected_samples": expected_samples,
        "sample_bytes": frame.sample_bytes(),
        "record_bytes": frame.record_bytes(),
        "estimated_storage_bytes": estimated_storage_bytes,
        "variables": variables,
        "reduction_suggestions": [
            "select fewer top-level fields",
            "slice arrays before capture",
            "split selectors across separate captures"
        ]
    }))
}

fn collect_hss_leaf_fields(
    layout: &AccessLayout,
    path: &str,
    byte_offset: u64,
    root_slice_start: Option<u64>,
    fields: &mut Vec<Value>,
) -> Result<(), JlinkError> {
    match layout {
        AccessLayout::Scalar {
            name,
            byte_size,
            encoding,
        } => fields.push(json!({
            "path": path,
            "byte_offset": byte_offset,
            "byte_length": byte_size,
            "type": name,
            "encoding": encoding
        })),
        AccessLayout::Pointer { byte_size } => fields.push(json!({
            "path": path,
            "byte_offset": byte_offset,
            "byte_length": byte_size,
            "type": "pointer"
        })),
        AccessLayout::Structure { members, .. } | AccessLayout::Union { members, .. } => {
            for member in members {
                collect_hss_leaf_fields(
                    member.layout(),
                    &format!("{path}.{}", member.name()),
                    byte_offset
                        .checked_add(member.byte_offset())
                        .ok_or_else(|| {
                            JlinkError::new(
                                ErrorCode::HssUnsupported,
                                "HSS leaf byte offset 溢出",
                                false,
                            )
                        })?,
                    None,
                    fields,
                )?;
            }
        }
        AccessLayout::Array {
            element,
            count: Some(count),
        } => {
            let element_bytes = element.byte_size().ok_or_else(|| {
                JlinkError::new(ErrorCode::HssUnsupported, "HSS array 元素长度未知", false)
            })?;
            let start = root_slice_start.unwrap_or(0);
            for local_index in 0..*count {
                let actual_index = start.checked_add(local_index).ok_or_else(|| {
                    JlinkError::new(ErrorCode::HssUnsupported, "HSS slice 数组索引溢出", false)
                })?;
                collect_hss_leaf_fields(
                    element,
                    &format!("{path}[{actual_index}]"),
                    byte_offset
                        .checked_add(local_index.saturating_mul(element_bytes))
                        .ok_or_else(|| {
                            JlinkError::new(
                                ErrorCode::HssUnsupported,
                                "HSS array leaf byte offset 溢出",
                                false,
                            )
                        })?,
                    None,
                    fields,
                )?;
            }
        }
        AccessLayout::Array { count: None, .. } => {
            return Err(JlinkError::new(
                ErrorCode::HssUnsupported,
                "HSS plan 不能包含未切片的不定长数组",
                false,
            ));
        }
    }
    Ok(())
}

fn hss_field_error(index: usize, field: &str, message: &str) -> JlinkError {
    JlinkError::new(ErrorCode::ValueInvalid, message, false)
        .with_detail("field", json!(format!("variables[{index}].{field}")))
        .with_detail("selector_index", json!(index))
}

fn parse_hss_raw_type(value: &str, index: usize) -> Result<HssRawValueType, JlinkError> {
    match value {
        "bytes" => Ok(HssRawValueType::Bytes),
        "u8" => Ok(HssRawValueType::U8),
        "u16" => Ok(HssRawValueType::U16),
        "u32" => Ok(HssRawValueType::U32),
        "u64" => Ok(HssRawValueType::U64),
        "i8" => Ok(HssRawValueType::I8),
        "i16" => Ok(HssRawValueType::I16),
        "i32" => Ok(HssRawValueType::I32),
        "i64" => Ok(HssRawValueType::I64),
        "f32" => Ok(HssRawValueType::F32),
        "f64" => Ok(HssRawValueType::F64),
        _ => Err(hss_field_error(
            index,
            "type",
            "必须为 bytes/u8/u16/u32/u64/i8/i16/i32/i64/f32/f64",
        )),
    }
}

fn hss_status_result(snapshot: &HssRunSnapshot) -> Result<Value, JlinkError> {
    let mut result = hss_start_result(snapshot)
        .as_object()
        .expect("HSS result is an object")
        .clone();
    result.insert("elapsed_us".to_owned(), json!(snapshot.elapsed_us));
    result.insert(
        "complete_records".to_owned(),
        json!(snapshot.complete_records),
    );
    if snapshot.state == HssRunState::Completed {
        result.remove("quality");
        return Ok(Value::Object(result));
    }
    if snapshot.quality.requested_rate_hz > 0 || snapshot.complete_records > 0 {
        let mut quality = serde_json::to_value(&snapshot.quality)
            .map_err(serialization_error)?
            .as_object()
            .expect("HssQualitySummary serializes as an object")
            .clone();
        quality.insert("integrity".to_owned(), json!(snapshot.integrity));
        result.insert("quality".to_owned(), Value::Object(quality));
    }
    if let Some((from_us, to_us)) = persisted_range(snapshot)? {
        result.insert("from_us".to_owned(), json!(from_us));
        result.insert("to_us".to_owned(), json!(to_us));
    }
    Ok(Value::Object(result))
}

fn hss_series(arguments: &Value, context: &str) -> Option<Vec<String>> {
    arguments.get("series").map(|value| {
        value
            .as_array()
            .unwrap_or_else(|| panic!("{context}.series passed MCP Schema"))
            .iter()
            .map(|item| {
                item.as_str()
                    .unwrap_or_else(|| panic!("{context}.series item passed MCP Schema"))
                    .to_owned()
            })
            .collect()
    })
}

fn persisted_range(snapshot: &HssRunSnapshot) -> Result<Option<(u64, u64)>, JlinkError> {
    match (
        snapshot.quality.clock.first_timestamp_us,
        snapshot.quality.clock.last_timestamp_us,
    ) {
        (None, None) => Ok(None),
        (Some(from_us), Some(last_us)) => last_us
            .checked_add(u64::from(snapshot.quality.clock.source_resolution_us))
            .map(|to_us| Some((from_us, to_us)))
            .ok_or_else(|| {
                JlinkError::new(
                    ErrorCode::FrameInvalid,
                    "HSS 已持久化范围结束边界溢出",
                    false,
                )
            }),
        _ => Err(JlinkError::new(
            ErrorCode::FrameInvalid,
            "HSS 已持久化范围只有一个时间边界",
            false,
        )),
    }
}

fn capture_not_found(arguments: &Value) -> JlinkError {
    let mut error = JlinkError::new(ErrorCode::ValueInvalid, "找不到已完成的 HSS capture", false);
    if let Some(capture_id) = arguments.get("capture_id") {
        error = error.with_detail("capture_id", capture_id.clone());
    }
    if let Some(capture_key) = arguments.get("capture_key") {
        error = error.with_detail("capture_key", capture_key.clone());
    }
    error
}

fn capture_id_from_resource_uri(uri: &str) -> Result<&str, JlinkError> {
    let Some(capture_id) = uri
        .strip_prefix("jlink-mcp://capture/")
        .and_then(|path| path.strip_suffix("/raw"))
    else {
        return Err(JlinkError::new(
            ErrorCode::ValueInvalid,
            "资源 URI 必须匹配 jlink-mcp://capture/{capture_id}/raw",
            false,
        ));
    };
    if capture_id.is_empty() || capture_id.contains('/') {
        return Err(JlinkError::new(
            ErrorCode::ValueInvalid,
            "资源 URI 必须包含一个有效的 capture_id",
            false,
        ));
    }
    Ok(capture_id)
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(mut attachment) = self.attachment.take() {
            let _ = attachment.shutdown();
        }
    }
}

fn target_spec(config: &ResolvedConfig) -> Result<TargetConnectionSpec, JlinkError> {
    if config.has_device_conflict() {
        return Err(JlinkError::new(
            ErrorCode::ConfigInvalid,
            "具体芯片型号存在冲突，请核对当前构建并明确配置 target.device",
            false,
        )
        .with_detail("field", json!("target.device"))
        .with_detail("conflicts", json!(config.profile.conflicts)));
    }
    TargetConnectionSpec::new(
        config.target.device.value.clone(),
        config.target.interface.value,
        config.target.speed_khz.value,
        config.probe.serial.as_ref().map(|serial| serial.value),
        None,
    )
}

fn program_image_path(arguments: &Value, config: &ResolvedConfig) -> Result<PathBuf, JlinkError> {
    let path = arguments
        .get("image")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| {
            config
                .firmware
                .image
                .as_ref()
                .map(|field| field.value.clone())
        })
        .ok_or_else(|| {
            JlinkError::new(
                ErrorCode::ConfigInvalid,
                "请求未提供 image，且 firmware.image 未配置",
                false,
            )
        })?;
    if path.is_absolute() {
        return Ok(path);
    }
    std::env::current_dir()
        .map(|directory| directory.join(path))
        .map_err(|error| {
            JlinkError::new(
                ErrorCode::ConfigInvalid,
                format!("无法把固件镜像路径解析为绝对路径：{error}"),
                false,
            )
        })
}

fn program_after(arguments: &Value) -> Result<ProgramAfter, JlinkError> {
    match arguments.get("after").and_then(Value::as_str) {
        Some("none") => Ok(ProgramAfter::None),
        Some("reset_halt") => Ok(ProgramAfter::ResetHalt),
        Some("reset_run") => Ok(ProgramAfter::ResetRun),
        _ => Err(JlinkError::new(
            ErrorCode::ValueInvalid,
            "after 必须是 none、reset_halt 或 reset_run",
            false,
        )),
    }
}

fn optional_address(arguments: &Value, name: &str) -> Result<Option<u64>, JlinkError> {
    arguments
        .get(name)
        .map(|value| {
            parse_address(
                value
                    .as_str()
                    .expect("MCP Schema guarantees hexadecimal address"),
                name,
            )
        })
        .transpose()
}

fn parse_address(value: &str, name: &str) -> Result<u64, JlinkError> {
    let digits = value.strip_prefix("0x").ok_or_else(|| {
        JlinkError::new(
            ErrorCode::ValueInvalid,
            format!("{name} 必须是 0x 十六进制地址"),
            false,
        )
    })?;
    u64::from_str_radix(digits, 16).map_err(|_| {
        JlinkError::new(
            ErrorCode::ValueInvalid,
            format!("{name} 超出 u64 地址范围"),
            false,
        )
    })
}

fn element_slice(arguments: &Value) -> Result<Option<ElementSlice>, JlinkError> {
    arguments
        .get("slice")
        .map(|slice| {
            let start = slice
                .get("start")
                .and_then(Value::as_u64)
                .expect("MCP Schema guarantees slice.start");
            let count = slice
                .get("count")
                .and_then(Value::as_u64)
                .expect("MCP Schema guarantees slice.count");
            ElementSlice::new(start, count)
        })
        .transpose()
}

fn required_u32(arguments: &Value, name: &str) -> Result<u32, JlinkError> {
    let value = arguments.get(name).and_then(Value::as_u64).ok_or_else(|| {
        JlinkError::new(
            ErrorCode::ValueInvalid,
            format!("HSS {name} 必须是无符号整数"),
            false,
        )
    })?;
    u32::try_from(value).map_err(|_| {
        JlinkError::new(
            ErrorCode::ValueInvalid,
            format!("HSS {name} 超出 u32 范围"),
            false,
        )
    })
}

fn write_verify(arguments: &Value) -> Result<WriteVerify, JlinkError> {
    match arguments.get("verify").and_then(Value::as_str) {
        None | Some("none") => Ok(WriteVerify::None),
        Some("readback") => Ok(WriteVerify::Readback),
        Some(_) => Err(JlinkError::new(
            ErrorCode::ValueInvalid,
            "verify 必须是 none 或 readback",
            false,
        )),
    }
}

fn decode_hex(value: &str) -> Result<Vec<u8>, JlinkError> {
    if value.is_empty() || value.len() > 8_192 || !value.len().is_multiple_of(2) {
        return Err(JlinkError::new(
            ErrorCode::ValueInvalid,
            "memory.data 必须包含 1 到 4096 字节的偶数长度十六进制数据",
            false,
        ));
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let text = std::str::from_utf8(pair).expect("hex pair is ASCII-compatible");
            u8::from_str_radix(text, 16).map_err(|_| {
                JlinkError::new(
                    ErrorCode::ValueInvalid,
                    "memory.data 包含非十六进制字符",
                    false,
                )
            })
        })
        .collect()
}

fn encode_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(data.len() * 2);
    for byte in data {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn expect_written(result: &DebugResult) -> Result<ToolCall, JlinkError> {
    match result {
        DebugResult::Written => Ok(ToolCall::success(json!({}))),
        DebugResult::Memory { .. }
        | DebugResult::Variable { .. }
        | DebugResult::Register { .. } => Err(debug_response_error(
            "Worker 对写入请求返回了错误的结果类型",
        )),
    }
}

fn debug_response_error(message: &str) -> JlinkError {
    JlinkError::new(ErrorCode::IpcProtocolError, message, false)
}

fn config_patch(values: &Map<String, Value>) -> Result<ConfigFile, JlinkError> {
    let interface = values
        .get("target.interface")
        .map(|value| match value.as_str() {
            Some("swd") => Ok(TargetInterface::Swd),
            Some("jtag") => Ok(TargetInterface::Jtag),
            _ => Err(config_value_error("target.interface")),
        })
        .transpose()?;
    let target = if values.keys().any(|key| key.starts_with("target.")) {
        Some(TargetConfig {
            device: optional_string(values, "target.device"),
            interface,
            speed_khz: optional_u32(values, "target.speed_khz")?,
        })
    } else {
        None
    };
    let symbols = values.contains_key("symbols.elf").then(|| SymbolsConfig {
        elf: optional_path(values, "symbols.elf"),
    });
    let firmware = values
        .contains_key("firmware.image")
        .then(|| FirmwareConfig {
            image: optional_path(values, "firmware.image"),
        });
    let jlink = values
        .keys()
        .any(|key| key.starts_with("jlink."))
        .then(|| JlinkConfig {
            dll_path: optional_path(values, "jlink.dll_path"),
            version: optional_string(values, "jlink.dll_version"),
            sha256: optional_string(values, "jlink.dll_sha256"),
        });
    let probe = if values.contains_key("probe.serial") {
        Some(ProbeConfig {
            serial: optional_u32(values, "probe.serial")?,
        })
    } else {
        None
    };
    let capture = values
        .contains_key("capture.max_bytes")
        .then(|| CaptureConfig {
            max_bytes: optional_u64(values, "capture.max_bytes"),
        });
    let profile = values
        .keys()
        .any(|key| key.starts_with("profile."))
        .then(|| profile_patch(values))
        .transpose()?;
    Ok(ConfigFile {
        target,
        symbols,
        firmware,
        jlink,
        probe,
        capture,
        profile,
    })
}

fn profile_patch(values: &Map<String, Value>) -> Result<FlashProfileConfig, JlinkError> {
    let flash_regions = values
        .get("profile.flash_regions")
        .map(profile_regions)
        .transpose()?
        .unwrap_or_default();
    let readable_ram = values
        .get("profile.readable_ram")
        .map(profile_regions)
        .transpose()?
        .unwrap_or_default();
    let loader_ram = values
        .get("profile.loader_ram")
        .map(profile_region)
        .transpose()?;
    let capabilities = values
        .get("profile.capabilities")
        .map(|value| {
            serde_json::from_value(value.clone()).map_err(|error| {
                JlinkError::new(
                    ErrorCode::ConfigInvalid,
                    format!("profile.capabilities 结构无效：{error}"),
                    false,
                )
            })
        })
        .transpose()?
        .unwrap_or_default();
    Ok(FlashProfileConfig {
        flash_regions,
        readable_ram,
        loader_ram,
        capabilities,
    })
}

fn profile_regions(value: &Value) -> Result<Vec<ProfileRegionConfig>, JlinkError> {
    value
        .as_array()
        .ok_or_else(|| config_value_error("profile regions"))?
        .iter()
        .map(profile_region)
        .collect()
}

fn profile_region(value: &Value) -> Result<ProfileRegionConfig, JlinkError> {
    let address = value
        .get("address")
        .and_then(Value::as_str)
        .ok_or_else(|| config_value_error("profile region.address"))?;
    let length = value
        .get("length")
        .and_then(Value::as_u64)
        .ok_or_else(|| config_value_error("profile region.length"))?;
    Ok(ProfileRegionConfig {
        address: parse_address(address, "profile region.address")?,
        length,
    })
}

fn optional_string(values: &Map<String, Value>, key: &str) -> Option<String> {
    values.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn optional_path(values: &Map<String, Value>, key: &str) -> Option<PathBuf> {
    optional_string(values, key).map(PathBuf::from)
}

fn optional_u32(values: &Map<String, Value>, key: &str) -> Result<Option<u32>, JlinkError> {
    values
        .get(key)
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| config_value_error(key))
        })
        .transpose()
}

fn optional_u64(values: &Map<String, Value>, key: &str) -> Option<u64> {
    values.get(key).and_then(Value::as_u64)
}

fn serialization_error(error: serde_json::Error) -> JlinkError {
    let message = error.to_string();
    drop(error);
    JlinkError::new(
        ErrorCode::InvalidResponse,
        format!("无法序列化 MCP 结果：{message}"),
        false,
    )
}

fn parse_window_query(
    arguments: &Value,
    offset: usize,
) -> Result<(CaptureWindowQuery, CaptureWindowMode), JlinkError> {
    let series = arguments
        .get("series")
        .and_then(Value::as_array)
        .expect("window.series passed MCP Schema")
        .iter()
        .map(|item| {
            item.as_str()
                .expect("window.series item passed MCP Schema")
                .to_owned()
        })
        .collect();
    let mode = match arguments
        .get("mode")
        .and_then(Value::as_str)
        .expect("window.mode passed MCP Schema")
    {
        "raw" => CaptureWindowMode::Raw,
        "transitions" => CaptureWindowMode::Transitions,
        "min_max" => CaptureWindowMode::MinMax {
            points: window_points(arguments)?,
        },
        "first_last" => CaptureWindowMode::FirstLast {
            points: window_points(arguments)?,
        },
        _ => unreachable!("window.mode passed closed MCP Schema"),
    };
    let limit =
        arguments
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(Ok(1_000_usize), |value| {
                usize::try_from(value).map_err(|_| {
                    JlinkError::new(ErrorCode::ValueInvalid, "window.limit 超出 usize", false)
                })
            })?;
    let query = CaptureWindowQuery::new(
        series,
        arguments["from_us"]
            .as_u64()
            .expect("window.from_us passed MCP Schema"),
        arguments["to_us"]
            .as_u64()
            .expect("window.to_us passed MCP Schema"),
        mode,
        limit,
    )?
    .with_offset(offset);
    Ok((query, mode))
}

fn window_points(arguments: &Value) -> Result<usize, JlinkError> {
    usize::try_from(
        arguments["points"]
            .as_u64()
            .expect("window.points passed MCP Schema"),
    )
    .map_err(|_| JlinkError::new(ErrorCode::ValueInvalid, "window.points 超出 usize", false))
}

fn merge_sample_bounds(current: (u64, u64), next: (u64, u64)) -> (u64, u64) {
    (current.0.min(next.0), current.1.max(next.1))
}

fn requested_sample_bounds(arguments: &Value, snapshot: &CaptureSnapshot) -> (u64, u64) {
    let clock = &snapshot.status().quality.clock;
    let capture_from = clock.first_timestamp_us.unwrap_or(0);
    let capture_to = clock
        .last_timestamp_us
        .unwrap_or(capture_from)
        .saturating_add(u64::from(clock.source_resolution_us));
    let from = arguments
        .get("from_us")
        .and_then(Value::as_u64)
        .unwrap_or(capture_from)
        .max(capture_from);
    let to = arguments
        .get("to_us")
        .and_then(Value::as_u64)
        .unwrap_or(capture_to)
        .min(capture_to);
    (from, to.max(from))
}

fn page_events(snapshot: &CaptureSnapshot, from_us: u64, to_us: u64) -> Vec<CaptureEvent> {
    let uncertainty = snapshot.status().quality.clock.mapping_error_us;
    capture_events(snapshot)
        .into_iter()
        .filter(|event| {
            uncertainty.is_none_or(|uncertainty| {
                event.end.us.saturating_add(uncertainty) >= from_us
                    && event.start.us.saturating_sub(uncertainty) < to_us
            })
        })
        .collect()
}

fn page_quality(
    snapshot: &CaptureSnapshot,
    from_us: u64,
    to_us: u64,
) -> Vec<jlink_domain::HssQualityEvent> {
    let uncertainty = snapshot.status().quality.clock.mapping_error_us;
    snapshot
        .status()
        .quality
        .events
        .iter()
        .filter(|event| {
            uncertainty.is_none_or(|uncertainty| {
                event.last_host_elapsed_us.saturating_add(uncertainty) >= from_us
                    && event.first_host_elapsed_us.saturating_sub(uncertainty) < to_us
            })
        })
        .cloned()
        .collect()
}

fn cursor_query_ordering(arguments: &Value) -> Result<&'static str, JlinkError> {
    match arguments.get("view").and_then(Value::as_str) {
        Some("changes") => Ok("changes:source-record:exact-before-rule-id-path:v1"),
        Some("window") => match arguments.get("mode").and_then(Value::as_str) {
            Some("raw") => Ok("window:raw:source-record:v1"),
            Some("transitions") => Ok("window:transitions:source-record:v1"),
            Some("min_max") => Ok("window:min-max:fixed-bucket:v1"),
            Some("first_last") => Ok("window:first-last:fixed-bucket:v1"),
            _ => Err(cursor_invalid("游标中的 window.mode 无效")),
        },
        Some("around_event") => Ok("around-event:changes:source-record:v1"),
        _ => Err(cursor_invalid("游标中的分页视图无效")),
    }
}

fn cursor_invalid(message: impl Into<String>) -> JlinkError {
    JlinkError::new(ErrorCode::CursorInvalid, message, false)
}

fn config_value_error(name: &str) -> JlinkError {
    JlinkError::new(
        ErrorCode::ConfigInvalid,
        format!("配置字段 {name} 的值无效"),
        false,
    )
}

#[cfg(test)]
mod worker_reuse_tests {
    use super::*;

    fn fixture(root: &Path, exe: PathBuf, dll: &Path, sha: &str) -> Runtime {
        let paths = ConfigPaths::new(root.join("jlink-mcp.toml"), root.join("user.toml"));
        std::fs::write(&paths.project, format!(
            "[target]\ndevice='FixtureDevice'\ninterface='swd'\nspeed_khz=1000\n[jlink]\ndll_path='{}'\nversion='6.98a'\nsha256='{sha}'\n",
            dll.display()
        )).unwrap();
        let serial = 1_000_000_000 + std::process::id();
        std::fs::write(&paths.user, format!("[probe]\nserial={serial}\n")).unwrap();
        Runtime::new(paths, exe, root.join("leases"))
    }

    #[test]
    fn ambiguous_discovery_blocks_live_access_until_a_concrete_selection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let mut runtime = fixture(
            path,
            path.join("absent.exe"),
            &path.join("absent.dll"),
            &"ab".repeat(32),
        );
        let file = &runtime.config_paths.project;
        let text = std::fs::read_to_string(file).unwrap();
        std::fs::write(file, text.replace("device='FixtureDevice'", "")).unwrap();
        std::fs::write(path.join("app.xcl"), "--device=IM942").unwrap();
        std::fs::write(path.join("old.jlink"), "Device=\"IM942KALBLT\"").unwrap();
        let inspect = |runtime: &Runtime| {
            let ToolCall::Success {
                structured_content, ..
            } = runtime.config_get().unwrap()
            else {
                panic!("config_get should expose the conflict");
            };
            structured_content
        };
        let before = inspect(&runtime);
        assert_eq!(before["conflicts"][0]["severity"], "blocking");
        assert_eq!(before["readiness"]["connect"]["static_ready"], false);
        let config = runtime.resolve().unwrap();
        assert_eq!(
            target_spec(&config).unwrap_err().code,
            ErrorCode::ConfigInvalid
        );
        let select = |device: &str| json!({"scope":"session","values":{"target.device":device}});
        for generic in ["ARM7", "Default", "Cortex-M4"] {
            assert!(runtime.config_set(&select(generic)).is_err());
        }
        runtime.config_set(&select("IM942")).unwrap();
        let after = inspect(&runtime);
        assert_eq!(after["conflicts"][0]["severity"], "trace");
        assert_eq!(after["readiness"]["connect"]["static_ready"], true);
        assert_eq!(
            target_spec(&runtime.resolve().unwrap()).unwrap().device(),
            "IM942"
        );
        std::fs::write(path.join("app.xcl"), "--device=IM942KALBLT").unwrap();
        let changed = inspect(&runtime);
        assert_eq!(changed["effective"]["target.device"], "IM942");
        assert!(
            changed["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "configured_device_mismatch")
        );
        assert!(runtime.attachment.is_none());
    }

    #[test]
    fn reuse_depends_on_effective_device_probe_and_dll() {
        let root = tempfile::tempdir().unwrap();
        let runtime = fixture(
            root.path(),
            root.path().join("absent.exe"),
            &root.path().join("absent.dll"),
            &"ab".repeat(32),
        );
        let current = runtime.resolve().unwrap();
        let mut next = current.clone();
        next.target.speed_khz.value = 2000;
        next.target.interface.value = TargetInterface::Jtag;
        next.jlink.sha256.value.make_ascii_uppercase();
        assert!(same_worker_config(&current, &next));
        next.target.device.value.push('C');
        assert!(!same_worker_config(&current, &next));
        next = current.clone();
        next.probe.serial.as_mut().unwrap().value += 1;
        assert!(!same_worker_config(&current, &next));
        next.probe.serial = None;
        assert!(!same_worker_config(&current, &next));
        next = current.clone();
        next.jlink.dll_path.value = root.path().join("other.dll");
        assert!(!same_worker_config(&current, &next));
        next = current.clone();
        next.jlink.version.value.push('b');
        assert!(!same_worker_config(&current, &next));
        next = current.clone();
        next.jlink.sha256.value = "cd".repeat(32);
        assert!(!same_worker_config(&current, &next));
    }

    #[test]
    #[ignore = "requires a built worker and selected DLL; never opens a probe"]
    fn real_worker_reuses_idle_process_without_target() {
        let root = tempfile::tempdir().unwrap();
        let dll = PathBuf::from(std::env::var_os("JLINK_MCP_T_P3_ABI_DLL").unwrap());
        let sha = std::env::var("JLINK_TEST_DLL_SHA256").unwrap();
        let mut runtime = fixture(
            root.path(),
            std::env::var_os("JLINK_TEST_WORKER").unwrap().into(),
            &dll,
            &sha,
        );
        let resolved = runtime.resolve().unwrap();
        validate_dll_identity(&resolved.jlink).unwrap();
        runtime.ensure_attachment(&resolved).unwrap();
        let pid = runtime.attachment.as_ref().unwrap().status.worker_pid;
        for round in 0..20 {
            let speed = if round % 2 == 0 { 2000 } else { 1000 };
            runtime
                .config_set(&json!({"scope":"session", "values":{
                    "target.device":"FixtureDevice", "target.speed_khz":speed,
                    "jlink.dll_sha256":sha
                }}))
                .unwrap();
            let updated = runtime.resolve().unwrap();
            assert_eq!(updated.target.speed_khz.value, speed);
            runtime.ensure_attachment(&updated).unwrap();
            let status = runtime
                .attachment
                .as_ref()
                .unwrap()
                .client
                .status()
                .unwrap();
            assert_eq!(status.worker_pid, pid);
            assert_eq!(status.connection_state, ConnectionState::Disconnected);
            assert_eq!(status.validation_runs, 0);
        }
        eprintln!("20 idle configuration updates retained worker PID {pid}");
        runtime
            .config_set(&json!({"scope":"session", "values":{"target.device":"OtherDevice"}}))
            .unwrap();
        assert!(runtime.attachment.is_none());
        let next = runtime.resolve().unwrap();
        runtime.ensure_attachment(&next).unwrap();
        assert!(runtime.attachment.as_ref().unwrap().spawned);
        runtime.disconnect().unwrap();
        assert!(runtime.attachment.is_none());
    }
}

#[cfg(test)]
mod hss_state_tests {
    use jlink_domain::{ErrorCode, HssDataIntegrity, HssDrainTiming, HssRunSnapshot, HssRunState};

    use super::{hss_start_result, hss_status_result};

    fn snapshot(state: HssRunState, integrity: HssDataIntegrity) -> HssRunSnapshot {
        HssRunSnapshot {
            capture_id: "cap-state".to_owned(),
            state,
            integrity,
            elapsed_us: 10,
            complete_records: 1,
            drain: HssDrainTiming::default(),
            quality: jlink_domain::HssQualitySummary::default(),
            writes: Vec::new(),
            failure_code: None,
            partial_available: false,
            reason: None,
            recoverable: None,
            recovery_notifications: Vec::new(),
        }
    }

    #[test]
    fn running_start_distinguishes_admission_from_first_complete_record() {
        let mut running = snapshot(HssRunState::Running, HssDataIntegrity::Unknown);
        for count in [0, 1, 25] {
            running.complete_records = count;
            let result = hss_start_result(&running);
            assert_eq!(result["state"], "running");
            assert_eq!(result["complete_records"], count);
            assert_eq!(
                hss_status_result(&running).unwrap()["complete_records"],
                count
            );
        }
    }

    #[test]
    fn failed_start_result_returns_terminal_facts_without_tool_error() {
        let mut failed = snapshot(HssRunState::Failed, HssDataIntegrity::Unknown);
        failed.failure_code = Some(ErrorCode::FrameInvalid);
        failed.partial_available = true;
        let result = hss_start_result(&failed);
        assert_eq!(result["state"], "failed");
        assert_eq!(result["failure_code"], "FRAME_INVALID");
        assert_eq!(result["partial_available"], true);
    }

    #[test]
    fn completed_degraded_start_result_exposes_integrity_quality() {
        let result = hss_start_result(&snapshot(
            HssRunState::Completed,
            HssDataIntegrity::Degraded,
        ));
        assert_eq!(result["state"], "completed");
        assert_eq!(result["quality"]["integrity"], "degraded");
        assert_eq!(result["quality"]["loss"]["evidence"], "unknown");
        assert!(result["quality"]["loss"].get("lost_samples").is_none());
        assert_eq!(result["quality"]["clock"]["source_resolution_us"], 1_000);
    }

    #[test]
    fn recovered_running_status_exposes_same_identity_and_elapsed_time() {
        let mut running = snapshot(HssRunState::Running, HssDataIntegrity::Unknown);
        running.quality.requested_rate_hz = 1_000;
        running.quality.expected_samples = 1_000;
        running.quality.actual_samples = 1;
        running.quality.clock.first_timestamp_us = Some(10_000);
        running.quality.clock.last_timestamp_us = Some(10_000);
        let result = hss_status_result(&running).expect("status result");
        assert_eq!(result["capture_id"], "cap-state");
        assert_eq!(result["state"], "running");
        assert_eq!(result["elapsed_us"], 10);
        assert_eq!(result["complete_records"], 1);
        assert_eq!(result["from_us"], 10_000);
        assert_eq!(result["to_us"], 11_000);
        assert_eq!(result["quality"]["integrity"], "unknown");
    }

    #[test]
    fn completed_status_is_a_compact_query_entrypoint() {
        let mut completed = snapshot(HssRunState::Completed, HssDataIntegrity::Unknown);
        completed.quality.requested_rate_hz = 1_000;
        completed.quality.expected_samples = 1_000;
        completed.quality.actual_samples = 996;
        completed.quality.clock.first_timestamp_us = Some(0);
        completed.quality.clock.last_timestamp_us = Some(995_000);
        let result = hss_status_result(&completed).expect("completed status result");
        assert_eq!(result["capture_id"], "cap-state");
        assert_eq!(result["state"], "completed");
        assert_eq!(result["elapsed_us"], 10);
        assert_eq!(result["complete_records"], 1);
        assert!(result.get("quality").is_none());
        assert!(result.get("from_us").is_none());
        assert!(result.get("to_us").is_none());
    }
}

#[cfg(test)]
mod hss_plan_tests {
    use std::fs;

    use jlink_domain::{AccessLayout, ScalarEncoding};
    use serde_json::json;
    use tempfile::tempdir;

    use super::{Runtime, collect_hss_leaf_fields, hss_plan_result};
    use crate::config::ConfigPaths;

    #[test]
    #[ignore = "requires the archived S1 IAR ELF under JLINK_TEST_IMAGES"]
    fn iar_bench_phase_plan_is_offline_and_profile_bounded() {
        let root = tempdir().unwrap();
        let project = root.path().join("jlink-mcp.toml");
        let elf = std::path::PathBuf::from(std::env::var("JLINK_TEST_IMAGES").unwrap())
            .join("IMG-S1/HM_C095_SCM_App.out");
        fs::write(&project, format!("[symbols]\nelf = '{}'\n[[profile.readable_ram]]\naddress = 536870912\nlength = 4096\n", elf.display())).unwrap();
        let mut runtime = Runtime::new(
            ConfigPaths::new(&project, root.path().join("user.toml")),
            root.path().join("absent.exe"),
            root.path().join("leases"),
        );
        let mut arguments = json!({
            "action": "plan", "duration_s": 3, "rate_hz": 100,
            "variables": [{"path":"gstHfpMotor.enPhase"}, {"path":"gstHfpMotor.stFeedback.bSpeedApplied"}, {"path":"gstHfpMotor.stBus.fRawV"}]
        });
        let plan = runtime.prepare_hss_start(&arguments).unwrap();
        assert_eq!(hss_plan_result(&plan).unwrap()["sample_bytes"], 6);
        arguments["variables"][0] = json!({"kind":"raw_address", "address":"0x200060E8", "length":1, "type":"u8", "endianness":"little"});
        let error = runtime.prepare_hss_start(&arguments).unwrap_err();
        assert!(error.message.contains("Profile readable RAM"));
        assert!(runtime.attachment.is_none());
    }

    #[test]
    fn raw_only_plan_is_offline_and_does_not_require_symbols_elf() {
        let root = tempdir().expect("runtime fixture root");
        let project = root.path().join("jlink-mcp.toml");
        let user = root.path().join("user.toml");
        fs::write(
            &project,
            format!(
                r#"
[target]
device = "FixtureDevice"
interface = "swd"
speed_khz = 1000

[jlink]
dll_path = "C:/missing/JLink_x64.dll"
version = "9.64"
sha256 = "{}"

[[profile.flash_regions]]
address = 0
length = 1048576

[[profile.readable_ram]]
address = 536870912
length = 4096
"#,
                "11".repeat(32)
            ),
        )
        .expect("project config");
        fs::write(&user, "[probe]\nserial = 1\n").expect("user config");
        let mut runtime = Runtime::new(
            ConfigPaths::new(&project, &user),
            root.path().join("jlink-worker.exe"),
            root.path().join("leases"),
        );
        let plan = runtime
            .prepare_hss_start(&json!({
                "action": "plan",
                "duration_s": 2,
                "rate_hz": 100,
                "variables": [{
                    "kind": "raw_address",
                    "address": "0x20000010",
                    "type": "u32",
                    "length": 4,
                    "endianness": "little"
                }]
            }))
            .expect("raw offline plan");
        assert!(runtime.attachment.is_none());
        assert!(plan.firmware().is_none());
        let result = hss_plan_result(&plan).expect("plan result");
        assert_eq!(result["expected_samples"], 200);
        assert_eq!(result["sample_bytes"], 4);
        assert_eq!(result["variables"][0]["evidence"], "raw_address");
        assert_eq!(result["variables"][0]["series"], "raw_20000010_u32");
        assert_eq!(
            result["variables"][0]["leaf_fields"][0]["path"],
            "raw_20000010_u32"
        );
    }

    #[test]
    fn sliced_dwarf_plan_reports_actual_array_indices() {
        let layout = AccessLayout::Array {
            element: Box::new(AccessLayout::Scalar {
                name: "uint16_t".to_owned(),
                byte_size: 2,
                encoding: ScalarEncoding::Unsigned,
            }),
            count: Some(2),
        };
        let mut fields = Vec::new();
        collect_hss_leaf_fields(&layout, "arr", 0, Some(5), &mut fields)
            .expect("bounded slice leaves");

        assert_eq!(fields[0]["path"], "arr[5]");
        assert_eq!(fields[0]["byte_offset"], 0);
        assert_eq!(fields[1]["path"], "arr[6]");
        assert_eq!(fields[1]["byte_offset"], 2);
    }

    #[test]
    fn public_profile_patch_enables_raw_plan_without_dll_target_or_probe() {
        let root = tempfile::tempdir().unwrap();
        let mut runtime = Runtime::new(
            ConfigPaths::new(
                root.path().join("project.toml"),
                root.path().join("user.toml"),
            ),
            root.path().join("no-worker.exe"),
            root.path().join("leases"),
        );
        let args = json!({"action":"config_set", "scope":"session", "values": {
            "profile.loader_ram":{"address":"0x20000000","length":4096},
            "profile.readable_ram":[{"address":"0x20000000","length":4096}]
        }});
        let schema = &crate::mcp::tool_catalog()[0]["inputSchema"];
        assert!(jsonschema::is_valid(schema, &args));
        assert!(runtime.config_set(&args).is_ok());
        let plan = runtime.prepare_hss_start(&json!({"action":"plan", "duration_s":1, "rate_hz":10, "variables":[{"kind":"raw_address","address":"0x20000010","type":"u32","length":4,"endianness":"little"}]})).unwrap();
        assert_eq!(plan.frame_layout().sample_bytes(), 4);
        assert!(runtime.attachment.is_none());
    }
}
