//! Linux: PipeWire for audio and devices (`pw-cat`, `pw-dump`, `wpctl`), ALSA for the
//! mic's capture control (`amixer`), and EasyEffects as the EQ host.

pub mod alsa;
pub mod easyeffects;
pub mod pipewire;
pub mod pw_cat;

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};

use super::{
    Applied, Device, Devices, EqHost, GainSetting, InputGain, Job, PresetCatalog, PresetCleanup,
    Routing, System, preset_name,
};
use crate::audio::{AudioBackend, Route};
use crate::eq::EqSet;

/// EasyEffects' virtual sink: where playback goes to pass through the EQ.
pub const EASYEFFECTS_SINK: &str = "easyeffects_sink";

/// Runs a command and returns its stdout.
///
/// # Errors
///
/// Fails if the program is missing or exits unsuccessfully.
pub fn run(prog: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(prog)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {prog} (is it installed?)"))?;
    if !out.status.success() {
        bail!(
            "{prog} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The real Linux system.
#[derive(Debug, Default)]
pub struct Linux {
    /// EasyEffects' bypass before the app first changed it (set by a job beside the screen).
    original_bypass: Arc<Mutex<Option<bool>>>,
    /// EasyEffects before the first apply, for a roll-back.
    before_apply: Option<easyeffects::Before>,
    /// Most recent preset loaded by CorrectSound in this session (bridges any delay before
    /// EasyEffects flushes `easyeffectsrc`).
    active_preset_override: Option<String>,
}

impl Linux {
    fn pipewire_volume(sink: &Device) -> Result<(f64, bool)> {
        pipewire::volume(&sink.id)
    }

    fn take_or_capture_before(&mut self) -> Result<easyeffects::Before> {
        if let Some(before) = self.before_apply.take() {
            return Ok(before);
        }
        let original_bypass = *self.original_bypass.lock().expect("bypass lock poisoned");
        Ok(easyeffects::Before {
            preset: easyeffects::last_output_preset(),
            bypass: match original_bypass {
                Some(b) => Some(b),
                None => easyeffects::bypass()?,
            },
            autoload: None,
        })
    }

    /// The presets that deleting unused ones must keep, besides those EasyEffects' files
    /// name: the one a roll-back loads again, and the one the running EasyEffects has loaded
    /// (its settings file can lag behind).
    fn presets_to_keep(&self) -> Vec<String> {
        let mut keep: Vec<String> = self
            .before_apply
            .iter()
            .flat_map(|b| b.preset.clone())
            .collect();
        keep.extend(self.active_preset_override.clone());
        if easyeffects::running() {
            keep.extend(easyeffects::last_output_preset());
        }
        keep
    }

    fn autoload_target_for(sink: &Device) -> Option<easyeffects::AutoloadTarget> {
        let route = pipewire::Dump::load()
            .ok()
            .and_then(|d| d.route_description(&sink.name))
            .or_else(|| {
                easyeffects::existing_route_for_device(&easyeffects::data_dir(), &sink.name)
            })
            .or_else(|| (!sink.description.is_empty()).then(|| sink.description.clone()))?;
        Some(easyeffects::AutoloadTarget {
            device: sink.name.clone(),
            description: sink.description.clone(),
            route,
        })
    }
}

impl System for Linux {
    fn name(&self) -> &'static str {
        "Linux (PipeWire, ALSA, EasyEffects)"
    }

    fn missing(&self) -> Vec<String> {
        let tools = [
            ("pw-dump", "pipewire"),
            ("pw-cat", "pipewire"),
            ("wpctl", "wireplumber"),
            ("amixer", "alsa-utils"),
        ];
        tools
            .iter()
            .filter(|(t, _)| {
                Command::new("sh")
                    .args(["-c", &format!("command -v {t}")])
                    .stdout(Stdio::null())
                    .status()
                    .map_or(true, |s| !s.success())
            })
            .map(|(t, p)| format!("{t} (package: {p})"))
            .collect()
    }

    fn devices(&mut self) -> Result<Devices> {
        let dump = pipewire::Dump::load()?;
        let mut devices = dump.devices();
        devices.eq_host = Some(EqHost {
            name: "EasyEffects".into(),
            running: dump.easyeffects_running(),
        });
        devices.preferred_sink = dump
            .easyeffects_output()
            .or_else(easyeffects::configured_output_device)
            .filter(|n| devices.sinks.iter().any(|s| &s.name == n))
            .or_else(|| {
                dump.default_sink()
                    .filter(|n| devices.sinks.iter().any(|s| &s.name == n))
            })
            .or_else(|| devices.sinks.first().map(|s| s.name.clone()));
        Ok(devices)
    }

    fn find_input(&mut self, name: &str) -> Result<Option<Device>> {
        Ok(pipewire::Dump::load()?.node_by_name(name))
    }

    fn input_gain(&mut self, mic: &Device) -> Result<InputGain> {
        let (volume, muted) = pipewire::volume(&mic.id)?;
        let mut settings = vec![GainSetting {
            label: "PipeWire input volume".into(),
            value: format!("{volume:.2}{}", if muted { " (muted)" } else { "" }),
            at_unity: (volume - 1.0).abs() < 1e-3 && !muted,
        }];
        let card = pipewire::Dump::load()
            .ok()
            .and_then(|d| d.alsa_card(&mic.name));
        let control = match &card {
            Some(card) => alsa::capture_control(card)?,
            None => None,
        };
        settings.push(match control {
            Some(a) => GainSetting {
                label: "ALSA capture control".into(),
                value: format!(
                    "{}/{}{}",
                    a.value,
                    a.max,
                    if a.switch_on { "" } else { " (switched off)" }
                ),
                at_unity: a.value == a.max && a.switch_on,
            },
            None => GainSetting {
                label: "ALSA capture control".into(),
                value: "none".into(),
                at_unity: true,
            },
        });
        Ok(InputGain { settings })
    }

    fn set_input_unity(&mut self, mic: &Device) -> Result<()> {
        let (volume, muted) = pipewire::volume(&mic.id)?;
        let id = mic.id.as_str();
        // Only what changes is registered, so the summary on exit lists only that.
        if (volume - 1.0).abs() >= 1e-3 {
            let vol = format!("{volume:.4}");
            let registered = crate::restore::register_command(
                "mic-volume",
                &format!("The mic's input volume in PipeWire is back to {volume:.2}."),
                &["wpctl", "set-volume", id, &vol],
            );
            if let Err(e) = run("wpctl", &["set-volume", id, "1.0"]) {
                if registered {
                    crate::restore::forget("mic-volume");
                }
                return Err(e);
            }
        }
        if muted {
            let registered = crate::restore::register_command(
                "mic-mute",
                "The mic is muted again, as it was.",
                &["wpctl", "set-mute", id, "1"],
            );
            if let Err(e) = run("wpctl", &["set-mute", id, "0"]) {
                if registered {
                    crate::restore::forget("mic-mute");
                }
                return Err(e);
            }
        }
        if let Some(card) = pipewire::Dump::load()?.alsa_card(&mic.name)
            && let Some(ctl) = alsa::capture_control(&card)?
        {
            alsa::set_unity(&card, &ctl)?;
        }
        Ok(())
    }

    fn input_gain_help(&self) -> &'static str {
        "check it with wpctl and alsamixer"
    }

    fn output_volume(&mut self, sink: &Device) -> Result<f64> {
        Ok(Self::pipewire_volume(sink)?.0)
    }

    fn set_output_volume(&mut self, sink: &Device, volume: f64) -> Result<()> {
        let id = sink.id.as_str();
        let current = Self::pipewire_volume(sink)?.0;
        let target = volume.clamp(0.0, 1.5);
        if (current - target).abs() < 1e-4 {
            return Ok(());
        }
        let key = format!("sink-volume-{id}");
        let registered = crate::restore::register_command(
            &key,
            &format!(
                "The volume of {} is back to {current:.2}.",
                sink.description
            ),
            &["wpctl", "set-volume", id, &format!("{current:.4}")],
        );
        if let Err(e) = run("wpctl", &["set-volume", id, &format!("{target:.4}")]) {
            if registered {
                crate::restore::forget(&key);
            }
            return Err(e);
        }
        Ok(())
    }

    fn eq_bypass(&mut self) -> Result<Option<bool>> {
        easyeffects::bypass()
    }

    fn bypass_eq(&mut self, bypass: bool) -> Job {
        let original = Arc::clone(&self.original_bypass);
        Box::new(move || {
            let mut registered = false;
            if let Some(current) = easyeffects::bypass()? {
                original
                    .lock()
                    .expect("bypass lock poisoned")
                    .get_or_insert(current);
                // Nothing to put back when it already was as asked.
                if current != bypass {
                    let (arg, what) = if current {
                        ("1", "EasyEffects is bypassed again, as it was.")
                    } else {
                        (
                            "2",
                            "EasyEffects is on again (it was bypassed while measuring, so the \
                             bare speakers were measured).",
                        )
                    };
                    registered = crate::restore::register_command(
                        "easyeffects-bypass",
                        what,
                        &["easyeffects", "-b", arg],
                    );
                }
            }
            if let Err(e) = easyeffects::set_bypass(bypass) {
                if registered {
                    crate::restore::forget("easyeffects-bypass");
                }
                return Err(e);
            }
            Ok(())
        })
    }

    fn audio(&mut self, mic: &Device, sink: &Device) -> Box<dyn AudioBackend> {
        Box::new(pw_cat::PwCat::new(&mic.name, &sink.name))
    }

    fn check_routing(&mut self, route: Route, sink: &Device) -> Result<Routing> {
        Ok(pipewire::Dump::load()?.check_routing(pw_cat::PLAYBACK_NODE, route, sink))
    }

    fn apply_eq(
        &mut self,
        eq: &EqSet,
        name: &str,
        backup_parent: &Path,
        sink: &Device,
    ) -> Result<Applied> {
        let before = self.take_or_capture_before()?;
        if let Err(e) = easyeffects::ensure_backup_dir(backup_parent) {
            self.before_apply = Some(before);
            return Err(e);
        }
        if let Err(e) = easyeffects::ensure_multi_output_setup(backup_parent, Some(sink), true) {
            self.before_apply = Some(before);
            return Err(e);
        }
        let target = Self::autoload_target_for(sink);
        let (applied, file) = match easyeffects::apply(
            eq,
            name,
            backup_parent,
            target.as_ref(),
            before.autoload.as_ref(),
        ) {
            Ok(done) => done,
            Err(e) => {
                self.before_apply = Some(before);
                return Err(e);
            }
        };
        self.active_preset_override = Some(name.to_owned());
        self.before_apply = Some(easyeffects::Before {
            autoload: before.autoload.or(file),
            ..before
        });
        // EasyEffects is now active with the installed EQ; exit must not override its
        // bypass state or undo a later rollback.
        crate::restore::forget("easyeffects-bypass");
        crate::restore::forget("easyeffects-temp");
        Ok(applied)
    }

    fn save_named_preset(&mut self, eq: &EqSet, name: &str) -> Result<std::path::PathBuf> {
        easyeffects::write_named_preset(eq, name)
    }

    fn load_temporary_eq(
        &mut self,
        eq: &EqSet,
        name: &str,
        backup_parent: &Path,
    ) -> Result<Applied> {
        let before = self.take_or_capture_before()?;
        // Register an exit/panic/signal restore step before touching EasyEffects so a
        // mid-benchmark exit never leaves EasyEffects stranded on a temporary preset.
        let restore_before = before.clone();
        let registered = crate::restore::register(
            "easyeffects-temp",
            "EasyEffects is back to its previous preset after the benchmark.",
            move || {
                let _ = easyeffects::restore_preset_and_bypass(&restore_before);
            },
        );
        let applied = match easyeffects::load_temporary(eq, name, backup_parent) {
            Ok(done) => done,
            Err(e) => {
                if registered {
                    crate::restore::forget("easyeffects-temp");
                }
                self.before_apply = Some(before);
                return Err(e);
            }
        };
        self.active_preset_override = Some(name.to_owned());
        self.before_apply = Some(before);
        Ok(applied)
    }

    fn reload_preset(&mut self, applied: &Applied) -> Result<()> {
        easyeffects::reload_preset(&applied.preset_name)?;
        self.active_preset_override = Some(applied.preset_name.clone());
        crate::restore::forget("easyeffects-temp");
        Ok(())
    }

    fn undo_eq(&mut self, applied: &Applied) -> Result<String> {
        let Some(before) = self.before_apply.take() else {
            bail!("nothing has been installed to roll back");
        };
        let prev_preset = before.preset.clone();
        let done = easyeffects::undo(&before, applied)
            .inspect_err(|_| self.before_apply = Some(before))?;
        self.active_preset_override = prev_preset;
        crate::restore::forget("easyeffects-bypass");
        crate::restore::forget("easyeffects-temp");
        Ok(done)
    }

    fn preset_names(&self) -> Vec<String> {
        easyeffects::preset_names(&easyeffects::data_dir())
    }

    fn unused_presets(&self) -> Result<PresetCleanup> {
        Ok(easyeffects::unused_presets(
            &easyeffects::config_dir(),
            &easyeffects::data_dir(),
            &self.presets_to_keep(),
        ))
    }

    fn delete_unused_presets(&mut self, agreed: &PresetCleanup) -> Result<PresetCleanup> {
        easyeffects::delete_unused_presets(
            &easyeffects::config_dir(),
            &easyeffects::data_dir(),
            &self.presets_to_keep(),
            agreed,
        )
    }

    fn preset_catalog(&mut self) -> Result<PresetCatalog> {
        let config = easyeffects::config_dir();
        let data = easyeffects::data_dir();
        let settings = easyeffects::HostSettings::load(&config, &data);
        let dump = pipewire::Dump::load().ok();
        let sinks = dump
            .as_ref()
            .map_or_else(Vec::new, pipewire::Dump::hardware_sinks);
        let default_sink = dump.as_ref().and_then(pipewire::Dump::default_sink);
        let status = easyeffects::host_status(&settings, default_sink.as_deref(), &sinks);
        Ok(easyeffects::catalog(
            &config,
            &data,
            status,
            self.active_preset_override.as_deref(),
        ))
    }

    fn configure_eq_host(&mut self, preferred_sink: Option<&Device>) -> Result<String> {
        let dump = pipewire::Dump::load().ok();
        let fallback_sink = preferred_sink.cloned().or_else(|| {
            let d = dump.as_ref()?;
            d.easyeffects_output()
                .and_then(|n| d.node_by_name(&n))
                .or_else(|| d.hardware_sinks().into_iter().next())
        });
        let backup_parent = crate::paths::data_dir();
        let actions =
            easyeffects::ensure_multi_output_setup(&backup_parent, fallback_sink.as_ref(), true)?;
        self.active_preset_override = None;
        if actions.is_empty() {
            Ok(
                "EasyEffects is already configured for per-output presets with Flat fallback."
                    .into(),
            )
        } else {
            Ok(format!("EasyEffects configured: {}.", actions.join("; ")))
        }
    }

    fn activate_preset(&mut self, name: &str) -> Result<()> {
        easyeffects::reload_preset(name)?;
        self.active_preset_override = Some(name.to_owned());
        crate::restore::forget("easyeffects-bypass");
        Ok(())
    }

    fn set_preset_autoload(&mut self, preset: &str, sink: &Device) -> Result<String> {
        let target = Self::autoload_target_for(sink).with_context(|| {
            format!(
                "could not determine the output port for {}",
                sink.description
            )
        })?;
        easyeffects::assign_autoload(&easyeffects::data_dir(), preset, &target)?;
        // If EasyEffects is currently playing to `sink`, load `preset` right away too.
        if easyeffects::running()
            && let Ok(dump) = pipewire::Dump::load()
            && (dump.easyeffects_output().as_deref() == Some(sink.name.as_str())
                || dump.default_sink().as_deref() == Some(sink.name.as_str()))
            && easyeffects::reload_preset(preset).is_ok()
        {
            self.active_preset_override = Some(preset.to_owned());
        }
        Ok(if target.description.is_empty() {
            target.route
        } else if target.route.is_empty() || target.description.contains(&target.route) {
            target.description
        } else {
            format!("{} ({})", target.description, target.route)
        })
    }

    fn clear_preset_autoload(&mut self, preset: &str, sink: Option<&Device>) -> Result<usize> {
        let config = easyeffects::config_dir();
        let data = easyeffects::data_dir();
        let removed = easyeffects::clear_autoload(&data, preset, sink)?;
        if removed > 0
            && easyeffects::running()
            && let settings = easyeffects::HostSettings::load(&config, &data)
            && settings.uses_fallback
            && settings.fallback_preset.as_deref() == Some(preset_name::FLAT)
            && settings.flat_preset_ok
        {
            let active = self
                .active_preset_override
                .clone()
                .or(settings.last_loaded_preset);
            if active.as_deref() == Some(preset)
                && easyeffects::reload_preset(preset_name::FLAT).is_ok()
            {
                self.active_preset_override = Some(preset_name::FLAT.to_owned());
            }
        }
        Ok(removed)
    }

    fn delete_preset(&mut self, name: &str) -> Result<String> {
        let config = easyeffects::config_dir();
        let data = easyeffects::data_dir();
        let settings = easyeffects::HostSettings::load(&config, &data);
        let was_active = self
            .active_preset_override
            .as_deref()
            .or(settings.last_loaded_preset.as_deref())
            == Some(name);
        let kernels = easyeffects::delete_single_preset(&config, &data, name)?;
        if was_active {
            self.active_preset_override = None;
            if easyeffects::running()
                && settings.flat_preset_ok
                && easyeffects::reload_preset(preset_name::FLAT).is_ok()
            {
                self.active_preset_override = Some(preset_name::FLAT.to_owned());
            }
        }
        if kernels.is_empty() {
            Ok(format!("Deleted preset {name}."))
        } else {
            Ok(format!(
                "Deleted preset {name} and FIR kernel {}.",
                kernels.join(", ")
            ))
        }
    }
}
