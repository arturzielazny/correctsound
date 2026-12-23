//! Remembers which output device each CorrectSound preset was created for
//! (`$XDG_DATA_HOME/correctsound/presets.toml`), and infers it from saved measurement
//! sessions for presets installed by earlier versions.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::files as fs;
use crate::platform::preset_name::{self, PresetOrigin};
use crate::platform::{Device, PresetAutoload};
use crate::session::Session;

/// Recorded origin of one preset CorrectSound wrote into the EQ host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetRecord {
    /// Stable output device name (`Device::name`).
    pub sink_name: String,
    /// Human-readable output device description (`Device::description`).
    pub sink_description: String,
    /// Correction method label (e.g. `"High-Res FIR"`), when known.
    #[serde(default)]
    pub method: Option<String>,
    /// Target preset and tuning tag (e.g. `"Natural"`), when known.
    #[serde(default)]
    pub target: Option<String>,
    /// Creation date (`YYYY-MM-DD`), when known.
    #[serde(default)]
    pub created: Option<String>,
}

/// Persistent ledger mapping preset names to [`PresetRecord`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetLedger {
    #[serde(default)]
    pub presets: BTreeMap<String, PresetRecord>,
}

impl PresetLedger {
    fn path() -> std::path::PathBuf {
        crate::paths::data_dir().join("presets.toml")
    }

    /// Loads the ledger, or returns an empty one when none exists yet.
    #[must_use]
    pub fn load() -> Self {
        fs::read_to_string(Self::path())
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// Saves the ledger; failures are ignored because it is descriptive metadata.
    pub fn save(&self) {
        let dir = crate::paths::data_dir();
        if let Ok(text) = toml::to_string(self) {
            let _ = fs::create_dir_all(&dir);
            let _ = fs::write(Self::path(), text);
        }
    }

    /// Records `preset_name` as created for `sink`, persisting immediately when `persist` is
    /// true (disabled in simulated runs so real user metadata is untouched).
    pub fn record(&mut self, preset_name: &str, record: PresetRecord, persist: bool) {
        self.presets.insert(preset_name.to_owned(), record);
        if persist {
            self.save();
        }
    }

    /// Removes deleted preset names from the ledger.
    pub fn remove_many<'a>(&mut self, names: impl IntoIterator<Item = &'a str>, persist: bool) {
        let mut changed = false;
        for name in names {
            if self.presets.remove(name).is_some() {
                changed = true;
            }
        }
        if changed && persist {
            self.save();
        }
    }

    /// Resolves a human-readable description of the output `preset_name` was measured for,
    /// combining explicit ledger records with saved sessions matching the preset's install date.
    #[must_use]
    pub fn measured_for(
        &self,
        preset_name: &str,
        simulated: bool,
        live_sinks: &[Device],
        all_autoloads: &[PresetAutoload],
    ) -> Option<String> {
        if let Some(rec) = self.presets.get(preset_name) {
            return Some(describe_sink(
                &rec.sink_name,
                Some(rec.sink_description.as_str()),
                live_sinks,
                all_autoloads,
            ));
        }
        let parsed = preset_name::parse_info(preset_name)?;
        if parsed.origin != PresetOrigin::Installed {
            return None;
        }
        let date_str = parsed.date?.format("%Y-%m-%d").to_string();
        let mut sinks: Vec<String> = Session::list()
            .into_iter()
            .filter(|(_, info)| info.simulated == simulated)
            .filter(|(dir, info)| {
                let dir_matches = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&date_str));
                let created_matches = info.created.starts_with(&date_str);
                dir_matches || created_matches
            })
            .map(|(_, info)| info.sink)
            .collect();
        sinks.sort();
        sinks.dedup();
        match sinks.as_slice() {
            [only] => Some(describe_sink(only, None, live_sinks, all_autoloads)),
            _ => None,
        }
    }
}

/// Best human-readable label for a sink named `sink_name`.
#[must_use]
pub fn describe_sink(
    sink_name: &str,
    recorded_description: Option<&str>,
    live_sinks: &[Device],
    all_autoloads: &[PresetAutoload],
) -> String {
    if let Some(live) = live_sinks
        .iter()
        .find(|s| s.name == sink_name && !s.description.is_empty())
    {
        return live.description.clone();
    }
    if let Some(desc) = recorded_description.filter(|d| !d.is_empty()) {
        return desc.to_owned();
    }
    if let Some(auto) = all_autoloads
        .iter()
        .find(|a| a.device == sink_name && !a.description.is_empty())
    {
        return auto.description.clone();
    }
    sink_name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn parses_new_and_legacy_preset_names() {
        let current = preset_name::parse_info("CS-07-261202-03-HighResFIR-Natural").expect("CS");
        assert_eq!(current.origin, PresetOrigin::Installed);
        assert_eq!(current.install_number, Some(7));
        assert_eq!(current.date, NaiveDate::from_ymd_opt(2026, 12, 2));
        assert_eq!(current.label.as_deref(), Some("High-Res FIR · Natural"));

        let deep = preset_name::parse_info("CS-08-261223-02-DeepModePEQ-Studio").expect("deep");
        assert_eq!(deep.label.as_deref(), Some("Deep-Mode PEQ · Studio"));

        let bal = preset_name::parse_info("CS-Compare-01-BalancedPEQ-Warm").expect("balanced");
        assert_eq!(bal.origin, PresetOrigin::Compare);
        assert_eq!(bal.label.as_deref(), Some("Balanced PEQ · Warm"));

        let cs = preset_name::parse_info("CS-07-261202-04-MinPhaseFIR-Natural").expect("legacy CS");
        assert_eq!(cs.origin, PresetOrigin::Installed);
        assert_eq!(cs.install_number, Some(7));
        assert_eq!(cs.date, NaiveDate::from_ymd_opt(2026, 12, 2));
        assert_eq!(cs.label.as_deref(), Some("Min-phase FIR · Natural"));

        let coso =
            preset_name::parse_info("CoSo-010-02122026-MixedPhaseFIR-Natural").expect("CoSo");
        assert_eq!(coso.origin, PresetOrigin::Installed);
        assert_eq!(coso.install_number, Some(10));
        assert_eq!(coso.date, NaiveDate::from_ymd_opt(2026, 12, 2));
        assert_eq!(coso.label.as_deref(), Some("Mixed-phase FIR · Natural"));

        let old = preset_name::parse_info("CoSo-007-27112026").expect("old CoSo");
        assert_eq!(old.install_number, Some(7));
        assert_eq!(old.date, NaiveDate::from_ymd_opt(2026, 11, 27));
        assert_eq!(old.label, None);

        let cmp = preset_name::parse_info("CS-Compare-01-GentlePEQ-Warm").expect("compare");
        assert_eq!(cmp.origin, PresetOrigin::Compare);
        assert_eq!(cmp.label.as_deref(), Some("Gentle PEQ · Warm"));

        assert!(preset_name::parse_info("Flat").is_none());
        assert!(preset_name::parse_info("Music").is_none());
    }
}
