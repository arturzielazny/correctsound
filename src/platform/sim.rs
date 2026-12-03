//! The simulated platform, paired with the simulated room in [`crate::audio::sim`]: the
//! tests and `--simulate` run the whole wizard on it, on any OS, without playing a sound.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use super::{
    Applied, Device, Devices, EqHost, GainSetting, InputGain, PresetCleanup, Routing, System,
    preset_name,
};
use crate::audio::sim::{SimBackend, SimConfig, SimState};
use crate::audio::{AudioBackend, Route};
use crate::eq::EqSet;

/// Fake devices whose state lives in [`SimState`].
#[derive(Debug)]
pub struct SimSystem {
    config: SimConfig,
    state: Arc<Mutex<SimState>>,
    /// The simulated input volume; starts off unity so the gain screen has work to do.
    input_volume: f64,
    bypass: bool,
    /// The bypass before the app first changed it.
    original_bypass: Option<bool>,
    /// The EQ host as it was before the first apply (its EQ and bypass), for a roll-back.
    before_apply: Option<(Option<EqSet>, bool)>,
    /// The EQ most recently installed by [`Self::apply_eq`], so [`Self::reload_preset`] can
    /// restore it after a temporary benchmark without creating a new preset.
    installed_eq: Option<(String, EqSet)>,
    /// The preset the simulated EQ host has loaded now, by name (none once rolled back to an
    /// EQ from before the app, which has no name here).
    loaded: Option<String>,
}

impl SimSystem {
    #[must_use]
    pub fn new(config: SimConfig, state: Arc<Mutex<SimState>>) -> Self {
        Self {
            config,
            state,
            input_volume: 0.42,
            bypass: false,
            original_bypass: None,
            before_apply: None,
            installed_eq: None,
            loaded: None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SimState> {
        self.state.lock().expect("sim state lock poisoned")
    }

    /// Records that the simulated EQ host has a preset called `name`.
    fn hold(&mut self, name: &str) {
        let mut st = self.lock();
        if !st.presets.iter().any(|n| n == name) {
            st.presets.push(name.to_owned());
        }
    }
}

/// The output the simulated speakers are on.
pub const SINK: &str = "sim_output.analog-stereo";
/// How much quieter the mic hears an output other than the speakers, dB (a laptop's own
/// speakers across the room).
const OTHER_OUTPUT_DB: f64 = -45.0;

impl System for SimSystem {
    fn name(&self) -> &'static str {
        "simulator"
    }

    fn missing(&self) -> Vec<String> {
        Vec::new()
    }

    fn devices(&mut self) -> Result<Devices> {
        let st = self.lock();
        let mut sinks: Vec<Device> = st
            .other_outputs
            .iter()
            .enumerate()
            .map(|(i, (name, description))| Device {
                id: format!("{}", 10 + i),
                name: name.clone(),
                description: description.clone(),
                stereo: true,
            })
            .collect();
        sinks.push(Device {
            id: "2".into(),
            name: SINK.into(),
            description: "Simulated speakers".into(),
            stereo: true,
        });
        Ok(Devices {
            mic: st.mic_plugged.then(|| Device {
                id: "1".into(),
                name: "sim_input.UMIK-1".into(),
                description: "Simulated UMIK-1".into(),
                stereo: false,
            }),
            preferred_sink: Some(st.default_output.clone().unwrap_or_else(|| SINK.into())),
            sinks,
            other_streams: vec![],
            eq_host: Some(EqHost {
                name: "EasyEffects".into(),
                running: true,
            }),
        })
    }

    fn find_input(&mut self, name: &str) -> Result<Option<Device>> {
        Ok(self.devices()?.mic.filter(|m| m.name == name))
    }

    fn input_gain(&mut self, _mic: &Device) -> Result<InputGain> {
        Ok(InputGain {
            settings: vec![
                GainSetting {
                    label: "Input volume".into(),
                    value: format!("{:.2}", self.input_volume),
                    at_unity: (self.input_volume - 1.0).abs() < 1e-3,
                },
                GainSetting {
                    label: "Capture control".into(),
                    value: "127/127".into(),
                    at_unity: true,
                },
            ],
        })
    }

    fn set_input_unity(&mut self, _mic: &Device) -> Result<()> {
        self.input_volume = 1.0;
        Ok(())
    }

    fn input_gain_help(&self) -> &'static str {
        "the simulator should have set it; this is a bug"
    }

    fn output_volume(&mut self, _sink: &Device) -> Result<f64> {
        Ok(self.lock().sink_volume)
    }

    fn set_output_volume(&mut self, _sink: &Device, volume: f64) -> Result<()> {
        self.lock().sink_volume = volume.clamp(0.0, 1.5);
        Ok(())
    }

    fn eq_bypass(&mut self) -> Result<Option<bool>> {
        Ok(Some(self.bypass))
    }

    fn bypass_eq(&mut self, bypass: bool) -> super::Job {
        // The simulator answers at once: done here, nothing left for the job.
        self.original_bypass.get_or_insert(self.bypass);
        self.bypass = bypass;
        Box::new(|| Ok(()))
    }

    fn audio(&mut self, _mic: &Device, sink: &Device) -> Box<dyn AudioBackend> {
        let mut config = self.config.clone();
        if sink.name != SINK {
            for room in &mut config.rooms {
                room.gain_db += OTHER_OUTPUT_DB;
            }
        }
        Box::new(SimBackend::new(config, Arc::clone(&self.state)))
    }

    fn check_routing(&mut self, _route: Route, _sink: &Device) -> Result<Routing> {
        Ok(Routing::Ok)
    }

    fn apply_eq(
        &mut self,
        eq: &EqSet,
        name: &str,
        backup_parent: &Path,
        sink: &Device,
    ) -> Result<Applied> {
        if self.before_apply.is_none() {
            let eq = self.lock().eq.clone();
            self.before_apply = Some((eq, self.original_bypass.unwrap_or(self.bypass)));
        }
        self.lock().eq = Some(eq.clone());
        self.bypass = false;
        let preset_name = name.to_owned();
        self.installed_eq = Some((preset_name.clone(), eq.clone()));
        self.loaded = Some(preset_name.clone());
        self.hold(&preset_name);
        let path = backup_parent.join("CorrectSound.json");
        crate::files::write(
            &path,
            serde_json::to_string_pretty(&crate::eq::export::easyeffects_preset(eq))?,
        )?;
        Ok(Applied {
            preset_name,
            preset_path: path,
            backup_dir: backup_parent.join("easyeffects-backup (simulated, nothing changed)"),
            autoload: Some(sink.description.clone()),
        })
    }

    fn save_named_preset(&mut self, eq: &EqSet, name: &str) -> Result<std::path::PathBuf> {
        self.hold(name);
        let mut st = self.lock();
        if let Some(slot) = st.saved_presets.iter_mut().find(|(n, _)| n == name) {
            slot.1 = eq.clone();
        } else {
            st.saved_presets.push((name.to_owned(), eq.clone()));
        }
        Ok(std::path::PathBuf::from(format!("{name}.json (simulated)")))
    }

    fn load_temporary_eq(
        &mut self,
        eq: &EqSet,
        name: &str,
        backup_parent: &Path,
    ) -> Result<Applied> {
        if self.before_apply.is_none() {
            let prev = self.lock().eq.clone();
            self.before_apply = Some((prev, self.original_bypass.unwrap_or(self.bypass)));
        }
        self.lock().eq = Some(eq.clone());
        self.bypass = false;
        self.loaded = Some(name.to_owned());
        self.hold(name);
        let path = backup_parent.join(format!("{name}.json"));
        Ok(Applied {
            preset_name: format!("{name} (simulated)"),
            preset_path: path,
            backup_dir: backup_parent.join("easyeffects-backup (simulated, nothing changed)"),
            autoload: None,
        })
    }

    fn reload_preset(&mut self, applied: &Applied) -> Result<()> {
        if let Some((name, eq)) = &self.installed_eq
            && name == &applied.preset_name
        {
            self.lock().eq = Some(eq.clone());
            self.bypass = false;
            self.loaded = Some(name.clone());
            return Ok(());
        }
        anyhow::bail!(
            "simulated preset {} was not installed to reload",
            applied.preset_name
        )
    }

    fn undo_eq(&mut self, applied: &Applied) -> Result<String> {
        let Some((eq, bypass)) = self.before_apply.take() else {
            anyhow::bail!("nothing has been installed to roll back");
        };
        self.installed_eq = None;
        self.loaded = None;
        let had_eq = eq.is_some();
        self.lock().eq = eq;
        self.bypass = bypass;
        Ok(format!(
            "The simulated EQ host is back to how it was: {}. {} stays in its list.",
            if had_eq {
                "its earlier EQ loaded"
            } else {
                "no EQ"
            },
            applied.preset_name
        ))
    }

    fn preset_names(&self) -> Vec<String> {
        self.lock().presets.clone()
    }

    fn unused_presets(&self) -> Result<PresetCleanup> {
        // In use: the preset loaded now, and the installed one, which the host loads
        // automatically. The simulated host has no filter files apart from its presets.
        let in_use = |name: &String| {
            self.loaded.as_ref() == Some(name)
                || self.installed_eq.as_ref().is_some_and(|(n, _)| n == name)
        };
        let mut own: Vec<String> = self
            .lock()
            .presets
            .iter()
            .filter(|name| preset_name::is_own(name))
            .cloned()
            .collect();
        // By name, as a real host's folder lists them.
        own.sort();
        let (kept, deleted) = own.into_iter().partition(in_use);
        Ok(PresetCleanup {
            deleted,
            filter_files: Vec::new(),
            kept,
        })
    }

    fn delete_unused_presets(&mut self, agreed: &PresetCleanup) -> Result<PresetCleanup> {
        let mut done = self.unused_presets()?;
        done.deleted.retain(|name| agreed.deleted.contains(name));
        let mut st = self.lock();
        st.presets.retain(|name| !done.deleted.contains(name));
        st.saved_presets
            .retain(|(name, _)| !done.deleted.contains(name));
        Ok(done)
    }
}
