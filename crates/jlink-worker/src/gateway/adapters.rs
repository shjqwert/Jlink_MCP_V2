//! Exact-name policies for running attach and raw HSS reads.
mod project;
mod report;
pub use report::device_report;
use std::{collections::BTreeMap, env, fs, io::ErrorKind, path::Path};

use jlink_domain::{ErrorCode, JlinkError, TargetConnectionSpec};
use serde::Deserialize;

use super::{ConnectionMode, DEVICE_AREA_COUNT, DeviceArea, DeviceInfo};

#[derive(Default)]
pub(super) struct Adapters(BTreeMap<String, Adapter>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    device: Vec<Adapter>,
}

#[derive(Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Adapter {
    name: String,
    running_attach: Option<String>,
    core: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    expected_ram: Vec<Region>,
    #[serde(default)]
    ram: Vec<Region>,
}

#[derive(Clone, Copy, Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Region {
    address: u32,
    length: u32,
}

impl Region {
    fn end(self) -> u64 {
        u64::from(self.address) + u64::from(self.length)
    }
}

fn invalid(message: impl Into<String>) -> JlinkError {
    JlinkError::new(ErrorCode::ConfigInvalid, message, false)
}

impl Adapter {
    fn mode(&self) -> Result<ConnectionMode, JlinkError> {
        // Only constant DLL command arguments can come from this configuration.
        const CORES: &[&str] = &[
            "Cortex-M0",
            "Cortex-M0+",
            "Cortex-M3",
            "Cortex-M4",
            "Cortex-M7",
            "Cortex-M23",
            "Cortex-M33",
            "Cortex-M55",
            "Cortex-M85",
        ];
        match (self.running_attach.as_deref(), self.core.as_deref()) {
            (None | Some("device"), None) => Ok(ConnectionMode::Device),
            (Some("generic_core"), Some(core)) => CORES
                .iter()
                .copied()
                .find(|candidate| *candidate == core)
                .map(ConnectionMode::RunningAttach)
                .ok_or_else(|| invalid(format!("{} 内核名称不受支持", self.name))),
            _ => Err(invalid(format!(
                "{} running_attach 与 core 不匹配",
                self.name
            ))),
        }
    }

    fn matches_native_ram(&self, areas: &[DeviceArea; DEVICE_AREA_COUNT]) -> bool {
        let n = areas.iter().take_while(|area| area.size != 0).count();
        if n == 0 || areas[n..].iter().any(|area| area.size != 0) {
            return false;
        }
        if self.expected_ram.is_empty() {
            // Project-only shorthand. Never fabricate RAM for an unknown map
            // or discard an existing bank. The profile still gates every read.
            return areas[..n].iter().all(|area| {
                self.ram.iter().any(|region| {
                    region.address <= area.address
                        && u64::from(area.address) + u64::from(area.size) <= region.end()
                })
            });
        }
        let mut native = *areas;
        native[..n].sort_by_key(|area| area.address);
        n == self.expected_ram.len()
            && native
                .iter()
                .zip(&self.expected_ram)
                .all(|(area, r)| area.address == r.address && area.size == r.length)
    }

    fn apply_ram(&self, info: &mut DeviceInfo) -> bool {
        if self.ram.is_empty() || !self.matches_native_ram(&info.ram_areas) {
            return false;
        }
        // Callers revalidate Flash overlap on this local copy.
        info.ram_areas.fill(DeviceArea::default());
        for (area, r) in info.ram_areas.iter_mut().zip(&self.ram) {
            *area = DeviceArea {
                address: r.address,
                size: r.length,
            };
        }
        true
    }

    fn validate(&mut self) -> Result<(), JlinkError> {
        if self.name.trim() != self.name || self.name.contains(['*', '?', '\n', '\r', '\0']) {
            return Err(invalid("适配器必须指定完整芯片名"));
        }
        TargetConnectionSpec::validate_device(&self.name)?;
        let mode = self.mode()?;
        if self.ram.is_empty() && (!self.expected_ram.is_empty() || mode == ConnectionMode::Device)
        {
            return Err(invalid(format!(
                "{} 需要有效的附加规则或 RAM 分区",
                self.name
            )));
        }
        for regions in [&mut self.expected_ram, &mut self.ram] {
            regions.sort_by_key(|r| r.address);
            if regions.len() > DEVICE_AREA_COUNT
                || regions
                    .iter()
                    .any(|r| r.length == 0 || r.address < 0x1fff_0000 || r.end() > 0x4000_0000)
                || regions
                    .windows(2)
                    .any(|pair| pair[0].end() > u64::from(pair[1].address))
            {
                return Err(invalid(format!(
                    "{} RAM 分区越界、重叠、为空或过多",
                    self.name
                )));
            }
        }
        if !self.expected_ram.iter().all(|old| {
            self.ram
                .iter()
                .any(|new| new.address <= old.address && old.end() <= new.end())
        }) {
            return Err(invalid(format!("{} RAM 修正未包含原有区域", self.name)));
        }
        Ok(())
    }
}

impl Adapters {
    pub(super) fn load() -> Result<Self, JlinkError> {
        let mut adapters = Self::builtin()?;
        if let Some(root) = env::var_os("LOCALAPPDATA") {
            let path = Path::new(&root).join("jlink-mcp/device-adapters.toml");
            if !path.is_absolute() {
                return Err(invalid("LOCALAPPDATA 必须是绝对路径"));
            }
            adapters.extend_file(&path)?;
        }
        Ok(adapters)
    }

    pub(super) fn builtin() -> Result<Self, JlinkError> {
        let mut adapters = Self::default();
        adapters.extend(include_str!("devices.toml"))?;
        Ok(adapters)
    }

    fn extend_file(&mut self, path: &Path) -> Result<(), JlinkError> {
        match fs::read_to_string(path) {
            Ok(text) => self
                .extend(&text)
                .map_err(|e| invalid(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(invalid(format!("{}: {e}", path.display()))),
        }
    }

    pub(super) fn extend(&mut self, text: &str) -> Result<(), JlinkError> {
        let catalog: Catalog = toml::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|e| invalid(format!("设备适配配置无效: {e}")))?;
        for mut adapter in catalog.device {
            adapter.validate()?;
            if !adapter.ram.is_empty() && adapter.expected_ram.is_empty() {
                return Err(invalid("全局 RAM 规则需要 expected_ram"));
            }
            let key = adapter.name.to_ascii_uppercase();
            if self.0.contains_key(&key) {
                return Err(invalid(format!("设备适配重复或覆盖内置规则: {key}")));
            }
            self.0.insert(key, adapter);
        }
        Ok(())
    }

    fn get(&self, device: &str) -> Option<&Adapter> {
        self.0.get(&device.trim().to_ascii_uppercase())
    }

    pub(super) fn mode(&self, device: &str) -> Result<ConnectionMode, JlinkError> {
        self.get(device)
            .map_or(Ok(ConnectionMode::Device), Adapter::mode)
    }

    pub(super) fn adjust_hss_read_ram(&self, device: &str, info: &mut DeviceInfo) -> &'static str {
        let Some(policy) = self.get(device).filter(|p| !p.ram.is_empty()) else {
            return "database";
        };
        if policy.apply_ram(info) {
            "adapter_applied"
        } else {
            "native_ram_mismatch"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::DllGateway;
    use super::*;
    use jlink_domain::{MemoryRange, MemoryRegionKind};

    const SPLIT: &str = r#"
        [[device]]
        name = "Fixture-X"
        expected_ram = [{address=0x20000000,length=0x1000}]
        ram = [{address=0x24000000,length=0x8000}, {address=0x20000000,length=0x4000}]
    "#;

    #[test]
    fn user_rules_are_exact_independent_and_frozen_until_reload() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("device-adapters.toml");
        let mut rules = Adapters::builtin().unwrap();
        rules.extend_file(&file).unwrap();
        fs::write(&file, format!("{SPLIT}\n[[device]]\nname='Other-M7'\nrunning_attach='generic_core'\ncore='Cortex-M7'")).unwrap();
        rules.extend_file(&file).unwrap();
        fs::write(&file, "invalid").unwrap();
        assert_eq!(
            rules.mode("other-m7").unwrap(),
            ConnectionMode::RunningAttach("Cortex-M7")
        );
        for name in [
            "Other-M7A",
            "OtherM7",
            "Fixture-X",
            "STM32F407VG",
            "S32K144",
        ] {
            assert_eq!(rules.mode(name).unwrap(), ConnectionMode::Device);
        }
        assert_eq!(
            Adapters::builtin()
                .unwrap()
                .extend_file(&file)
                .unwrap_err()
                .code,
            ErrorCode::ConfigInvalid
        );
    }

    #[test]
    fn split_banks_require_database_match_and_reject_gaps_and_flash_overlap() {
        let mut rules = Adapters::builtin().unwrap();
        rules.extend(SPLIT).unwrap();
        let mut info = DeviceInfo::default();
        info.flash_areas[0].size = 0x1000;
        info.ram_areas[0] = DeviceArea {
            address: 0x2000_0000,
            size: 0x2000,
        };
        rules.adjust_hss_read_ram("Fixture-X", &mut info);
        assert_eq!(info.ram_areas[0].size, 0x2000);
        assert_eq!(info.ram_areas[1].size, 0);
        info.ram_areas[0].size = 0x1000;
        rules.adjust_hss_read_ram("Fixture-X", &mut info);
        let map = DllGateway::memory_map_from_info(&info).unwrap();
        let kind = |a, n| map.classify(MemoryRange::new(a, n).unwrap());
        assert_eq!(kind(0x2000_3fff, 1).unwrap(), MemoryRegionKind::Ram);
        assert_eq!(kind(0x2400_0000, 4).unwrap(), MemoryRegionKind::Ram);
        assert_eq!(kind(0x2100_0000, 4).unwrap(), MemoryRegionKind::Mmio);
        assert!(kind(0x2000_3fff, 2).is_err());
        info.flash_areas[0].address = 0x2400_0000;
        assert!(DllGateway::memory_map_from_info(&info).is_err());
    }

    #[test]
    fn reject_ambiguous_or_unsafe_device_rules() {
        for invalid in [
            SPLIT.replace("Fixture-X", "z20k146m"),
            SPLIT.replace("Fixture-X", "Fixture*"),
            SPLIT.replace("Fixture-X", "Cortex-M4"),
            SPLIT.replace("expected_ram", "expected_rma"),
            SPLIT.replace("0x24000000", "0x20000010"),
            SPLIT.replace("0x24000000", "0x40000000"),
            SPLIT.replace("0x24000000", "0xfffffff0"),
            SPLIT.replace("0x4000", "0x0100"),
            SPLIT.replace("0x8000", "0"),
            format!("{SPLIT}\n{SPLIT}"),
            format!("{SPLIT}\ncore='Cortex-M4'"),
            format!("{SPLIT}\nrunning_attach='generic_core'"),
            format!("{SPLIT}\nrunning_attach='generic_core'\ncore='unknown'"),
        ] {
            assert_eq!(
                Adapters::builtin()
                    .unwrap()
                    .extend(&invalid)
                    .unwrap_err()
                    .code,
                ErrorCode::ConfigInvalid
            );
        }
    }
}
