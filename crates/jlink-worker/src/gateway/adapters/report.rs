//! Read-only database inspection for the operator preparing a project adapter.

use std::{io::Read, path::PathBuf};

use jlink_domain::{JlinkError, TargetConnectionSpec};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Adapter, Adapters, DEVICE_AREA_COUNT, DeviceInfo, Region, invalid, project::Project};
use crate::{gateway::DllGateway, runtime::load_checked_dll};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    device: String,
    project_root: PathBuf,
    dll_path: PathBuf,
    dll_sha256: String,
    #[serde(default)]
    confirmed_ram: Vec<Region>,
}

/// Checks the selected device database and frozen adapter rules without opening
/// a probe, creating a capture store, or writing configuration.
///
/// # Errors
/// Rejects malformed input, DLL identity mismatch, unknown devices and unsafe maps.
pub fn device_report(input: impl Read) -> Result<Value, JlinkError> {
    let mut bytes = Vec::new();
    input
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(|e| invalid(e.to_string()))?;
    if bytes.len() > 65536 {
        return Err(invalid("设备检查输入超过 64 KiB"));
    }
    let request: Request = serde_json::from_slice(&bytes).map_err(|e| invalid(e.to_string()))?;
    let name = &request.device;
    TargetConnectionSpec::validate_device(name)?;
    if !request.dll_path.is_absolute()
        || !request.project_root.is_absolute()
        || !request.project_root.is_dir()
        || request.confirmed_ram.len() > DEVICE_AREA_COUNT
    {
        return Err(invalid(
            "设备检查需要 DLL 和现有工程目录的绝对路径，RAM 分区最多 32 个",
        ));
    }
    let mut gateway = load_checked_dll(&request.dll_path, &request.dll_sha256)?;
    gateway.bind_project(&request.project_root.join(".jlink-mcp/captures"));
    let mode = gateway
        .adapters
        .project_mode(name, &gateway.project_device)?;
    let native = gateway.checked_device_info(name, mode)?;
    let mut effective = native;
    let policy = gateway.adapters.adjust_hss_read_ram(name, &mut effective);
    DllGateway::memory_map_from_info(&effective)?;
    let proposal = propose_ram(&gateway.adapters, name, native, request.confirmed_ram)?;
    Ok(json!({
        "device": name,
        "attach_device": mode.dll_device(name),
        "project_adapter": matches!(&gateway.project_device, Ok(Some(_))),
        "native_ram": banks(&native),
        "hss_ram_policy": policy,
        "hss_ram_banks": banks(&effective),
        "suggested_toml": proposal,
    }))
}

fn banks(info: &DeviceInfo) -> Vec<Region> {
    info.ram_areas
        .iter()
        .take_while(|a| a.size != 0)
        .map(|a| Region {
            address: a.address,
            length: a.size,
        })
        .collect()
}

// Only explicitly supplied, independently confirmed regions may extend the
// database. Keep disjoint banks separate, including their gaps.
pub(super) fn propose_ram(
    rules: &Adapters,
    name: &str,
    mut info: DeviceInfo,
    mut ram: Vec<Region>,
) -> Result<Option<String>, JlinkError> {
    if ram.is_empty() {
        return Ok(None);
    }
    let mut effective = info;
    rules.adjust_hss_read_ram(name, &mut effective);
    let covered = banks(&effective);
    let contains =
        |outer: Region, inner: Region| outer.address <= inner.address && inner.end() <= outer.end();
    if ram.iter().any(|r| r.length == 0) {
        return Err(invalid("RAM 长度不能为零"));
    }
    ram.retain(|r| !covered.iter().any(|bank| contains(*bank, *r)));
    if ram.is_empty() {
        return Ok(None);
    }
    if rules.get(name).is_some() {
        return Err(invalid("该型号已有适配，请核对现有规则，不能自动覆盖"));
    }
    for bank in banks(&info) {
        if !ram.iter().any(|r| contains(*r, bank)) {
            ram.push(bank);
        }
    }
    let mut device = Adapter {
        name: name.to_owned(),
        running_attach: None,
        core: None,
        expected_ram: vec![],
        ram,
    };
    device.validate()?;
    if !device.apply_ram(&mut info) {
        return Err(invalid("无法确认设备库原生 RAM 分区"));
    }
    DllGateway::memory_map_from_info(&info)?;
    toml::to_string(&Project { device })
        .map(Some)
        .map_err(|e| invalid(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::super::DeviceArea;
    use super::*;

    #[test]
    fn proposals_reject_invalid_maps_and_never_replace_rules() {
        let rules = Adapters::builtin().unwrap();
        let mut info = DeviceInfo::default();
        info.flash_areas[0] = DeviceArea {
            address: 0x1fff_0000,
            size: 0x4000,
        };
        let request = |info, name: &str, address, length| {
            propose_ram(&rules, name, info, vec![Region { address, length }])
        };
        assert!(request(info, "Chip1", 0x1fff_8000, 4).is_err());
        info.ram_areas[0] = DeviceArea {
            address: 0x2000_0000,
            size: 0x4000,
        };
        assert_eq!(request(info, "Chip1", 0x2000_0000, 4).unwrap(), None);
        assert_eq!(request(info, "Z20K146M", 0x2000_6000, 4).unwrap(), None);
        assert!(request(info, "Z20K146M", 0x1fff_8000, 4).is_err());
        for (address, length) in [
            (0x1fff_8000, 0),
            (0x1fff_0000, 4),
            (0x1fff_ffff, 2),
            (0x3fff_ffff, 2),
            (0xffff_ffff, 2),
        ] {
            assert!(request(info, "Chip1", address, length).is_err());
        }
    }

    #[test]
    fn report_rejects_extra_fields_and_oversized_input_before_loading_dll() {
        let extra = br#"{"device":"Chip1","dll_path":"test","project_root":".","dll_sha256":"x","connect":true}"#;
        assert!(serde_json::from_slice::<Request>(extra).is_err());
        assert!(device_report(&vec![b' '; 65537][..]).is_err());
    }

    #[test]
    #[ignore = "requires the pinned 6.98a database with SPD1179 and no user override, never opens a probe"]
    fn offline_report_round_trips_without_writing_project_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut request = json!({
            "device": "SPD1179",
            "project_root": dir.path(),
            "dll_path": std::env::var("JLINK_MCP_T_P3_ABI_DLL").unwrap(),
            "dll_sha256": "00".repeat(32),
            "confirmed_ram": [{"address":0x1fff_8420,"length":0x6fe0}]
        });
        let report = |input: &Value| device_report(input.to_string().as_bytes());
        assert!(report(&request).is_err());
        request["dll_sha256"] = json!(std::env::var("JLINK_TEST_DLL_SHA256").unwrap());
        let first = report(&request).unwrap();
        assert_eq!(first["hss_ram_policy"], "database");
        assert_eq!(first["project_adapter"], false);
        assert!(dir.path().read_dir().unwrap().next().is_none());
        let rule = first["suggested_toml"].as_str().unwrap();
        let path = dir.path().join(".jlink-mcp");
        std::fs::create_dir(&path).unwrap();
        let file = path.join("device-adapter.toml");
        std::fs::write(&file, rule).unwrap();
        let second = report(&request).unwrap();
        assert_eq!(second["native_ram"], first["native_ram"]);
        assert_eq!(second["hss_ram_policy"], "adapter_applied");
        assert_eq!(second["hss_ram_banks"][0]["address"], 0x1fff_8420);
        assert!(second["suggested_toml"].is_null());
        request["device"] = json!("S32K144");
        assert!(report(&request).is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), rule);
        assert!(!path.join("captures").exists());
    }
}
