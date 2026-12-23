//! Preset manager screen: view every preset in the EQ host, what it is for, which output
//! loads it automatically, configure multi-output routing with the `Flat` fallback preset,
//! activate or assign presets, and delete individual or unused presets.

use std::collections::BTreeMap;

use super::keys::KeyCode;
use super::{App, InstallState, Overlay};
use crate::platform::{Device, PresetAutoload, PresetCatalog, PresetEntry, preset_name};

/// State of the preset management overlay (`correctsound presets`, `p` on Setup, `m` on Compare).
#[derive(Debug, Clone, Default)]
pub struct PresetsState {
    pub catalog: PresetCatalog,
    /// Highlighted preset row in `catalog.presets`.
    pub cursor: usize,
    /// Selected target output device in `app.devices.sinks` (for `a` assign / `f` configure).
    pub output_index: usize,
    /// Preset name awaiting a second `x` (or `y`) press to confirm deletion.
    pub confirm_delete: Option<String>,
    /// Precomputed "measured for" output description per preset name (refreshed on state change,
    /// never during frame rendering).
    pub measured_for: BTreeMap<String, String>,
    /// Error reading the EQ host's catalog, when the platform has no EQ host or reading fails.
    pub error: Option<String>,
}

impl PresetsState {
    /// Currently highlighted preset entry, if any exist.
    #[must_use]
    pub fn selected(&self) -> Option<&PresetEntry> {
        self.catalog.presets.get(self.cursor)
    }
}

impl App {
    /// Opens the preset management screen immediately (works without a mic or measurement).
    pub fn open_presets(&mut self) {
        self.restore_audition_if_active();
        self.presets.output_index = self.sink_index;
        self.presets.confirm_delete = None;
        self.refresh_presets();
        self.open_overlay(Overlay::Presets);
    }

    /// Target output device currently selected on the Presets screen.
    #[must_use]
    pub fn presets_target_sink(&self) -> Option<&Device> {
        let sinks = &self.devices.as_ref()?.sinks;
        sinks
            .get(self.presets.output_index)
            .or_else(|| sinks.first())
    }

    /// Reloads the EQ host's preset catalog, configuration status, and origin metadata.
    pub fn refresh_presets(&mut self) {
        let prev_name = self.presets.selected().map(|p| p.name.clone());
        let first_load = self.presets.catalog.presets.is_empty() && prev_name.is_none();
        let sink_count = self.devices.as_ref().map_or(0, |d| d.sinks.len());
        if sink_count == 0 {
            self.presets.output_index = 0;
        } else if self.presets.output_index >= sink_count {
            self.presets.output_index = sink_count - 1;
        }

        match self.system.preset_catalog() {
            Ok(catalog) => {
                let live_sinks: &[Device] =
                    self.devices.as_ref().map_or(&[], |d| d.sinks.as_slice());
                let all_autoloads: Vec<PresetAutoload> = catalog
                    .presets
                    .iter()
                    .flat_map(|p| p.autoloads.iter().cloned())
                    .collect();
                let simulated = self.simulated();
                let mut measured_for = BTreeMap::new();
                for entry in &catalog.presets {
                    if let Some(where_for) = self.preset_ledger.measured_for(
                        &entry.name,
                        simulated,
                        live_sinks,
                        &all_autoloads,
                    ) {
                        measured_for.insert(entry.name.clone(), where_for);
                    }
                }
                let next_cursor = if let Some(prev) = prev_name {
                    catalog
                        .presets
                        .iter()
                        .position(|p| p.name == prev)
                        .unwrap_or_else(|| {
                            self.presets
                                .cursor
                                .min(catalog.presets.len().saturating_sub(1))
                        })
                } else if first_load {
                    catalog.presets.iter().position(|p| p.active).unwrap_or(0)
                } else {
                    0
                };
                self.presets.catalog = catalog;
                self.presets.cursor = next_cursor;
                self.presets.measured_for = measured_for;
                self.presets.error = None;
            }
            Err(e) => {
                self.presets.catalog = PresetCatalog::default();
                self.presets.cursor = 0;
                self.presets.measured_for.clear();
                self.presets.error = Some(format!("{e:#}"));
            }
        }
    }

    pub(super) fn key_presets(&mut self, code: KeyCode) {
        if let Some(target_name) = self.presets.confirm_delete.take() {
            if matches!(code, KeyCode::Char('x' | 'y') | KeyCode::Delete) {
                self.delete_single_preset_named(&target_name);
            } else {
                self.message = Some(format!("Kept preset {target_name}."));
            }
            return;
        }

        let count = self.presets.catalog.presets.len();
        let sink_count = self.devices.as_ref().map_or(0, |d| d.sinks.len());
        match code {
            KeyCode::Up | KeyCode::Char('k') if count > 0 => {
                self.presets.cursor = self.presets.cursor.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') if count > 0 => {
                self.presets.cursor = (self.presets.cursor + 1).min(count - 1);
            }
            KeyCode::PageUp if count > 0 => {
                self.presets.cursor = self.presets.cursor.saturating_sub(8);
            }
            KeyCode::PageDown if count > 0 => {
                self.presets.cursor = (self.presets.cursor + 8).min(count - 1);
            }
            KeyCode::Home if count > 0 => self.presets.cursor = 0,
            KeyCode::End if count > 0 => self.presets.cursor = count - 1,
            KeyCode::Tab | KeyCode::Right if sink_count > 0 => {
                self.presets.output_index = (self.presets.output_index + 1) % sink_count;
            }
            KeyCode::BackTab | KeyCode::Left if sink_count > 0 => {
                self.presets.output_index =
                    (self.presets.output_index + sink_count - 1) % sink_count;
            }
            KeyCode::Char('f' | 's') => self.configure_host_from_presets(),
            KeyCode::Enter | KeyCode::Char('l') => self.activate_selected_preset(),
            KeyCode::Char('a') => self.assign_selected_preset(),
            KeyCode::Char('u') => self.unassign_selected_preset(),
            KeyCode::Char('x') | KeyCode::Delete => self.prompt_delete_selected_preset(),
            KeyCode::Char('D') => self.ask_delete_presets(),
            KeyCode::Char('r') => {
                self.poll_devices();
                self.refresh_presets();
                self.message = Some("Refreshed presets and audio outputs.".into());
            }
            KeyCode::Char('i') => self.open_overlay(Overlay::Info { technical: false }),
            KeyCode::Esc | KeyCode::Char('q') => {
                if self.options.presets_only {
                    self.quit = true;
                } else {
                    self.overlay = None;
                    self.message = None;
                }
            }
            _ => {}
        }
    }

    fn configure_host_from_presets(&mut self) {
        if self.devices.as_ref().is_none_or(|d| d.eq_host.is_none()) {
            self.message = Some("No EQ program is available on this system.".into());
            return;
        }
        let target_sink = self.presets_target_sink().cloned();
        match self.system.configure_eq_host(target_sink.as_ref()) {
            Ok(msg) => {
                self.poll_devices();
                self.refresh_presets();
                self.message = Some(msg);
            }
            Err(e) => {
                self.message = Some(format!(
                    "Could not configure {}: {e:#}",
                    self.eq_host_name()
                ))
            }
        }
    }

    fn activate_selected_preset(&mut self) {
        let Some(name) = self.presets.selected().map(|p| p.name.clone()) else {
            self.message = Some("No preset selected to load.".into());
            return;
        };
        if !self.eq_host_running() {
            self.message = Some(format!(
                "{} is not running; press f to start and configure it first.",
                self.eq_host_name()
            ));
            return;
        }
        match self.system.activate_preset(&name) {
            Ok(()) => {
                let host = self.eq_host_name().to_owned();
                self.refresh_presets();
                self.message = Some(format!("Loaded {name} in {host}."));
            }
            Err(e) => self.message = Some(format!("Could not load {name}: {e:#}")),
        }
    }

    fn assign_selected_preset(&mut self) {
        let Some(name) = self.presets.selected().map(|p| p.name.clone()) else {
            self.message = Some("No preset selected to assign.".into());
            return;
        };
        let Some(sink) = self.presets_target_sink().cloned() else {
            self.message = Some("No output device found to assign this preset to.".into());
            return;
        };
        match self.system.set_preset_autoload(&name, &sink) {
            Ok(target) => {
                let host = self.eq_host_name().to_owned();
                self.refresh_presets();
                self.message = Some(format!(
                    "{host} will now load {name} automatically for {target}."
                ));
            }
            Err(e) => self.message = Some(format!("Could not assign {name}: {e:#}")),
        }
    }

    fn unassign_selected_preset(&mut self) {
        let Some(entry) = self.presets.selected().cloned() else {
            self.message = Some("No preset selected.".into());
            return;
        };
        if entry.autoloads.is_empty() {
            self.message = Some(format!(
                "{} is not assigned to any output automatically.",
                entry.name
            ));
            return;
        }
        let target_sink = self.presets_target_sink().cloned();
        match self
            .system
            .clear_preset_autoload(&entry.name, target_sink.as_ref())
        {
            Ok(0) => {
                self.message = Some(format!("{} had no matching output assignment.", entry.name));
            }
            Ok(removed) => {
                self.refresh_presets();
                self.message = Some(if removed == 1 {
                    format!("Removed automatic output assignment from {}.", entry.name)
                } else {
                    format!(
                        "Removed {removed} automatic output assignments from {}.",
                        entry.name
                    )
                });
            }
            Err(e) => {
                self.message = Some(format!("Could not unassign {}: {e:#}", entry.name));
            }
        }
    }

    fn prompt_delete_selected_preset(&mut self) {
        let Some(entry) = self.presets.selected().cloned() else {
            self.message = Some("No preset selected to delete.".into());
            return;
        };
        if entry.name == preset_name::FLAT && entry.is_fallback {
            self.message = Some(format!(
                "{} is the active pass-through fallback for outputs without EQ and cannot be deleted.",
                preset_name::FLAT
            ));
            return;
        }
        self.message = None;
        self.presets.confirm_delete = Some(entry.name);
    }

    fn delete_single_preset_named(&mut self, name: &str) {
        match self.system.delete_preset(name) {
            Ok(msg) => {
                let persist = !self.simulated();
                self.preset_ledger.remove_many([name], persist);
                if let InstallState::Installed {
                    applied, extras, ..
                } = &mut self.compare.install
                {
                    extras.retain(|(_, extra)| extra != name);
                    if applied.preset_name == name {
                        self.compare.install = InstallState::NotInstalled;
                    }
                }
                self.compare.exported_presets.retain(|p| p != name);
                self.refresh_next_preset();
                self.refresh_presets();
                self.message = Some(msg);
            }
            Err(e) => self.message = Some(format!("Could not delete {name}: {e:#}")),
        }
    }
}
