use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
};

use jlink_domain::JlinkError;
use serde::Deserialize;

use super::{Adapter, Adapters, ConnectionMode, invalid};

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Project {
    pub(super) device: Adapter,
}

impl Adapters {
    pub(in crate::gateway) fn load_project(
        &mut self,
        captures: &Path,
    ) -> Result<Option<String>, JlinkError> {
        let Some(dir) = captures.parent().filter(|p| p.ends_with(".jlink-mcp")) else {
            return Ok(None);
        };
        let path = dir.join("device-adapter.toml");
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(invalid(format!("{}: {e}", path.display()))),
        };
        let mut text = String::new();
        file.take(65537)
            .read_to_string(&mut text)
            .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
        if text.len() > 65536 {
            return Err(invalid("工程设备配置超过 64 KiB"));
        }
        let Project { mut device } = toml::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
        device.validate()?;
        let name = device.name.to_ascii_uppercase();
        if let Some(existing) = self.get(&name) {
            // Omitted fields inherit the existing policy, including its exact
            // native RAM match. Project files cannot weaken a built-in rule.
            if (device.running_attach.is_some() && existing.mode()? != device.mode()?)
                || (!device.ram.is_empty() && existing.ram != device.ram)
                || (!device.expected_ram.is_empty() && existing.expected_ram != device.expected_ram)
            {
                return Err(invalid(format!("工程适配与 {name} 内置或用户规则冲突")));
            }
        } else {
            self.0.insert(name.clone(), device);
        }
        Ok(Some(name))
    }

    pub(in crate::gateway) fn project_mode(
        &self,
        device: &str,
        project: &Result<Option<String>, JlinkError>,
    ) -> Result<ConnectionMode, JlinkError> {
        if let Some(expected) = project.as_ref().map_err(Clone::clone)?
            && !expected.eq_ignore_ascii_case(device.trim())
        {
            return Err(invalid(format!(
                "工程适配型号 {expected} 与 target.device {device} 不一致，请重新核对工程"
            )));
        }
        self.mode(device)
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{DeviceArea, DeviceInfo};
    use super::*;
    use std::fs;

    const SIMPLE: &str = r#"
[device]
name = "Example-M7"
core = "Cortex-M7"
running_attach = "generic_core"
[[device.ram]]
address = 0x20000000
length = 0x20000
"#;

    #[test]
    fn reuse_after_rebuild_and_freeze_until_next_worker() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".jlink-mcp");
        let captures = dir.join("captures");
        fs::create_dir_all(&captures).unwrap();
        let path = dir.join("device-adapter.toml");
        let mut rules = Adapters::builtin().unwrap();
        let absent = rules.load_project(&captures);
        assert_eq!(
            rules.project_mode("Example-M7", &absent).unwrap(),
            ConnectionMode::Device
        );
        fs::write(&path, SIMPLE).unwrap();
        for version in ["first", "rebuilt"] {
            for file in [
                "app.ewp",
                "app.icf",
                "app.map",
                "chip.h",
                "chip.JLinkScript",
            ] {
                fs::write(temp.path().join(file), version).unwrap();
            }
            let mut rules = Adapters::builtin().unwrap();
            let project = rules.load_project(&captures);
            assert_eq!(
                rules.project_mode("example-m7", &project).unwrap(),
                ConnectionMode::RunningAttach("Cortex-M7")
            );
            assert!(rules.project_mode("Example-M7X", &project).is_err());
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
            if version == "rebuilt" {
                fs::write(&path, "invalid").unwrap();
                assert!(rules.project_mode("Example-M7", &project).is_ok());
                assert!(
                    Adapters::builtin()
                        .unwrap()
                        .load_project(&captures)
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn project_ram_covers_verified_lower_bank_without_changing_normal_access() {
        use super::super::super::DllGateway;
        use jlink_domain::{MemoryRange, MemoryRegionKind};

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".jlink-mcp");
        fs::create_dir_all(&dir).unwrap();
        // Regression samples from local MAP/ICF files, never global permissions.
        for (name, native, size, lower, address) in [
            ("SPD1179", 0x2000_0000, 0x4000, 0x1fff_8420, 0x1fff_b540),
            ("Z20K144MS", 0x2000_0000, 0x8000, 0x1fff_8800, 0x1fff_98e8),
            (
                "YTM32B1MD14",
                0x1fff_8000,
                0x0001_0000,
                0x1fff_0400,
                0x1fff_3dc0,
            ),
        ] {
            let mut info = DeviceInfo::default();
            info.flash_areas[0].size = 0x0010_0000;
            info.ram_areas[0] = DeviceArea {
                address: native,
                size,
            };
            let range = MemoryRange::raw(address, 4).unwrap();
            let mut rules = Adapters::builtin().unwrap();
            assert!(DllGateway::check_hss_ram(&rules, name, info, &[range]).is_err());
            let end = if name == "SPD1179" {
                0x1fff_f400
            } else {
                native
            };
            let confirmed = vec![super::super::Region {
                address: lower,
                length: end - lower,
            }];
            let config = super::super::report::propose_ram(&rules, name, info, confirmed.clone())
                .unwrap()
                .unwrap();
            fs::write(dir.join("device-adapter.toml"), config).unwrap();
            rules.load_project(&dir.join("captures")).unwrap();
            assert_eq!(
                super::super::report::propose_ram(&rules, name, info, confirmed).unwrap(),
                None
            );
            DllGateway::check_hss_ram(&rules, name, info, &[range]).unwrap();
            let crossing = MemoryRange::raw(u64::from(end) - 1, 2).unwrap();
            assert!(DllGateway::check_hss_ram(&rules, name, info, &[crossing]).is_err());
            let outside = MemoryRange::raw(u64::from(lower) - 1, 1).unwrap();
            assert!(DllGateway::check_hss_ram(&rules, name, info, &[outside]).is_err());
            assert_eq!(
                DllGateway::memory_map_from_info(&info)
                    .unwrap()
                    .classify(range)
                    .unwrap(),
                MemoryRegionKind::Mmio
            );
        }
    }

    #[test]
    fn simplified_ram_requires_native_banks_and_preserves_builtin_constraints() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".jlink-mcp");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("device-adapter.toml");
        let captures = dir.join("captures");
        for name in ["Example-M7", "Z20K146M"] {
            let mut rules = Adapters::builtin().unwrap();
            fs::write(
                &path,
                SIMPLE
                    .replace("Example-M7", name)
                    .replace("Cortex-M7", "Cortex-M4"),
            )
            .unwrap();
            rules.load_project(&captures).unwrap();
            let mut info = DeviceInfo::default();
            rules.adjust_hss_read_ram(name, &mut info);
            assert_eq!(info.ram_areas[0].size, 0);
            info.ram_areas[0] = DeviceArea {
                address: 0x2000_0000,
                size: 0x1000,
            };
            info.ram_areas[1] = DeviceArea {
                address: 0x2400_0000,
                size: 0x4000,
            };
            rules.adjust_hss_read_ram(name, &mut info);
            assert_eq!(info.ram_areas[0].size, 0x1000);
            info.ram_areas[1] = DeviceArea::default();
            rules.adjust_hss_read_ram(name, &mut info);
            assert_eq!(
                info.ram_areas[0].size,
                if name == "Z20K146M" { 0x1000 } else { 0x2_0000 }
            );
        }
        for bad in [
            SIMPLE.replace("Example-M7", "Z20K146M"),
            SIMPLE.replace("0x20000000", "0x40000000"),
            SIMPLE.replace("0x20000\n", "0\n"),
        ] {
            fs::write(&path, bad).unwrap();
            assert!(
                Adapters::builtin()
                    .unwrap()
                    .load_project(&captures)
                    .is_err()
            );
        }
    }
}
