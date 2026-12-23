//! EasyEffects control via its command line (`easyeffects -b`, `-l`) and preset files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::eq::EqSet;
use crate::eq::export::{
    easyeffects_convolver_preset, easyeffects_flat_preset, easyeffects_preset,
};
use crate::platform::preset_name;
use crate::platform::{
    Applied, Device, EqHostStatus, HostCheck, PresetAutoload, PresetCatalog, PresetCleanup,
    PresetEntry,
};

/// EasyEffects' configuration directory (`$XDG_CONFIG_HOME/easyeffects`).
#[must_use]
pub fn config_dir() -> PathBuf {
    crate::paths::xdg_config_home().join("easyeffects")
}

/// EasyEffects' data directory (`$XDG_DATA_HOME/easyeffects`).
#[must_use]
pub fn data_dir() -> PathBuf {
    crate::paths::xdg_data_home().join("easyeffects")
}

/// Runs `easyeffects` with a timeout (it talks to the running instance and exits).
fn cli(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("easyeffects");
    cmd.args(args).env("LC_ALL", "C");
    // EasyEffects 8 initialises Qt's QApplication even for pure CLI queries (-b, -a, -l);
    // without a display (TTY, SSH, headless), Qt aborts with SIGABRT unless offscreen is set.
    if std::env::var_os("QT_QPA_PLATFORM").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var_os("DISPLAY").is_none()
    {
        cmd.env("QT_QPA_PLATFORM", "offscreen");
    }
    run_with_timeout(
        cmd,
        Duration::from_secs(10),
        &format!("easyeffects {}", args.join(" ")),
    )
}

/// Runs `cmd` while draining stdout concurrently (so large output never fills the pipe
/// buffer and deadlocks), killing and reaping the child if it exceeds `timeout`.
fn run_with_timeout(mut cmd: Command, timeout: Duration, label: &str) -> Result<String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("running {label}"))?;
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        if let Some(mut s) = stdout {
            use std::io::Read;
            let _ = s.read_to_string(&mut out);
        }
        out
    });
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            let out = reader.join().unwrap_or_default();
            if !status.success() {
                bail!("{label} failed");
            }
            return Ok(out);
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{label} timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// True if an EasyEffects process is running.
pub fn running() -> bool {
    Command::new("pgrep")
        .args(["-x", "easyeffects"])
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Global bypass state: `Some(true)` bypassed, `Some(false)` active, `None` not running.
///
/// # Errors
///
/// Fails if the CLI fails or answers something unexpected.
pub fn bypass() -> Result<Option<bool>> {
    if !running() {
        return Ok(None);
    }
    match cli(&["-b", "3"])?.trim() {
        "1" => Ok(Some(true)),
        "2" => Ok(Some(false)),
        other => bail!("unexpected answer from easyeffects -b 3: {other:?}"),
    }
}

/// Sets global bypass.
///
/// # Errors
///
/// Fails if the CLI fails.
pub fn set_bypass(on: bool) -> Result<()> {
    cli(&["-b", if on { "1" } else { "2" }])?;
    Ok(())
}

/// The output preset EasyEffects loaded last, if it says.
#[must_use]
pub fn last_output_preset() -> Option<String> {
    let name = cli(&["-a", "output"]).ok()?.trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// An autoload file written during this session, and whether a pre-existing file was
/// backed up before CorrectSound first wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoloadBackup {
    pub path: PathBuf,
    pub had_original: bool,
}

/// What EasyEffects was doing before the first apply, to roll back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Before {
    /// The output preset it had loaded last.
    pub preset: Option<String>,
    /// Its global bypass before the app changed it.
    pub bypass: Option<bool>,
    /// The autoload file the apply wrote (a copy of any file it replaced is in the
    /// backup).
    pub autoload: Option<AutoloadBackup>,
}

/// Reloads an existing EasyEffects output preset by name and disables global bypass.
///
/// # Errors
///
/// Fails if EasyEffects rejects the preset or bypass cannot be cleared.
pub fn reload_preset(name: &str) -> Result<()> {
    let out = cli(&["-l", name])?;
    if out.contains("does not exist") {
        bail!("EasyEffects did not find the preset {name}");
    }
    set_bypass(false)
}

/// Restores EasyEffects' previously loaded preset and global bypass from `before` (leaving
/// autoload untouched).
///
/// # Errors
///
/// Fails if EasyEffects rejects the preset or bypass cannot be restored.
pub fn restore_preset_and_bypass(before: &Before) -> Result<String> {
    let loaded = match &before.preset {
        Some(name) => {
            let out = cli(&["-l", name])?;
            if out.contains("does not exist") {
                bail!("EasyEffects no longer has the preset {name} it had loaded before");
            }
            format!("preset {name} loaded again")
        }
        // Nothing to load: its effects as they were cannot be named, so they are bypassed.
        None => {
            set_bypass(true)?;
            "it had no preset loaded before, so its effects are bypassed now".to_owned()
        }
    };
    if before.preset.is_some()
        && let Some(on) = before.bypass
    {
        set_bypass(on)?;
    }
    Ok(loaded)
}

/// Rolls EasyEffects back to `before`: the autoload file as it was, the preset it had
/// loaded, its bypass. Returns what was done, for the user.
///
/// # Errors
///
/// Fails if the autoload file cannot be put back or EasyEffects rejects the preset.
pub fn undo(before: &Before, applied: &Applied) -> Result<String> {
    if let Some(autoload) = &before.autoload {
        restore_autoload(autoload, &applied.backup_dir)?;
    }
    let loaded = restore_preset_and_bypass(before)?;
    Ok(format!(
        "EasyEffects is back to how it was: {loaded}. {} stays in its presets, to load \
         again any time.",
        applied.preset_name
    ))
}

/// Puts an autoload file written by [`set_autoload`] back as it was: the copy of the one
/// it replaced, from `backup_dir`, or no file when there was none before the first apply.
fn restore_autoload(autoload: &AutoloadBackup, backup_dir: &Path) -> Result<()> {
    if autoload.had_original {
        let copy = backup_dir
            .join("autoload-output")
            .join(autoload.path.file_name().unwrap_or_default());
        if copy.exists() {
            fs::copy(&copy, &autoload.path)
                .with_context(|| format!("restoring {}", autoload.path.display()))?;
        }
    } else if autoload.path.exists() {
        fs::remove_file(&autoload.path)
            .with_context(|| format!("removing {}", autoload.path.display()))?;
    }
    Ok(())
}

/// `outputDevice` from `easyeffectsrc`, if set.
#[must_use]
pub fn configured_output_device() -> Option<String> {
    let text = fs::read_to_string(config_dir().join("db/easyeffectsrc")).ok()?;
    let mut in_section = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_section = line == "[StreamOutputs]";
        } else if in_section && let Some(v) = line.strip_prefix("outputDevice=") {
            return Some(v.to_owned());
        }
    }
    None
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else {
            fs::copy(entry.path(), &dest)
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// The output EasyEffects should load a preset for automatically: the sink's node name
/// and description, and the description of its active route (port).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoloadTarget {
    pub device: String,
    pub description: String,
    pub route: String,
}

/// The file EasyEffects 8 looks up for an output: `<node name>:<route description>.json`,
/// with "/" replaced (presets_autoload_manager.cpp); only its `preset-name` is read.
fn autoload_path(dir: &Path, target: &AutoloadTarget) -> PathBuf {
    dir.join(format!(
        "{}:{}.json",
        target.device.replace('/', "_"),
        target.route.replace('/', "_")
    ))
}

/// Makes `preset` the one EasyEffects loads for `target`, at startup and whenever that
/// output becomes active. An autoload file it replaces is copied to `backup_dir` first
/// (only when `existing` has not already recorded this file's pre-session state). Returns
/// the file written and whether a pre-existing file was backed up.
fn set_autoload(
    dir: &Path,
    target: &AutoloadTarget,
    preset: &str,
    backup_dir: &Path,
    existing: Option<&AutoloadBackup>,
) -> Result<AutoloadBackup> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = autoload_path(dir, target);
    let had_original = if let Some(prev) = existing.filter(|p| p.path == path) {
        prev.had_original
    } else if path.exists() {
        let saved = backup_dir.join("autoload-output");
        let copy = saved.join(path.file_name().unwrap_or_default());
        if !copy.exists() {
            fs::create_dir_all(&saved)?;
            fs::copy(&path, &copy).with_context(|| format!("backing up {}", path.display()))?;
        }
        true
    } else {
        false
    };
    let json = serde_json::json!({
        "device": target.device,
        "device-description": target.description,
        "device-profile": target.route,
        "preset-name": preset,
    });
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    fs::write(&path, serde_json::to_string_pretty(&json)?)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(AutoloadBackup { path, had_original })
}

/// Writes `eq` as an EasyEffects output preset named `name` (plus `<name>.irs` when `eq` is
/// a FIR kernel) without loading it or touching autoload.
///
/// # Errors
///
/// Fails if the preset or `.irs` kernel file cannot be written.
pub fn write_named_preset(eq: &EqSet, name: &str) -> Result<PathBuf> {
    let dir = data_dir().join("output");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{name}.json"));
    let value = if let Some(stereo) = eq.exported_fir_samples() {
        let irs_dir = data_dir().join("irs");
        fs::create_dir_all(&irs_dir).with_context(|| format!("creating {}", irs_dir.display()))?;
        let irs_path = irs_dir.join(format!("{name}.irs"));
        let bytes = crate::session::encode_stereo_wav(&stereo)?;
        fs::write(&irs_path, bytes).with_context(|| format!("writing {}", irs_path.display()))?;
        easyeffects_convolver_preset(name)
    } else {
        easyeffects_preset(eq)
    };
    let json = serde_json::to_string_pretty(&value)?;
    fs::write(&path, json).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Copies EasyEffects' live `db/` into `<backup_parent>/easyeffects-backup` once per session.
pub(super) fn ensure_backup_dir(backup_parent: &Path) -> Result<PathBuf> {
    let backup_dir = backup_parent.join("easyeffects-backup");
    let db = config_dir().join("db");
    // Applying again in the same session must keep the backup of the settings from
    // before the first apply, not replace it with our own preset.
    if !backup_dir.exists() {
        if db.is_dir() {
            copy_dir(&db, &backup_dir.join("db"))?;
        } else {
            fs::create_dir_all(&backup_dir)?;
        }
    }
    Ok(backup_dir)
}

/// Backs up the live settings, writes the preset `name`, loads it and turns bypass off. With an
/// `autoload` target the preset also becomes the one EasyEffects loads for that output, so
/// it survives EasyEffects restarting without saving its state.
///
/// Returns the autoload backup state, if any, beside what was applied.
///
/// # Errors
///
/// Fails if the backup or preset cannot be written, or EasyEffects rejects the preset.
pub fn apply(
    eq: &EqSet,
    name: &str,
    backup_parent: &Path,
    autoload: Option<&AutoloadTarget>,
    existing_autoload: Option<&AutoloadBackup>,
) -> Result<(Applied, Option<AutoloadBackup>)> {
    let backup_dir = ensure_backup_dir(backup_parent)?;
    let path = write_named_preset(eq, name)?;
    reload_preset(name)?;
    let (autoload, file) = match autoload {
        Some(target) => {
            let dir = data_dir().join("autoload/output");
            let file = set_autoload(&dir, target, name, &backup_dir, existing_autoload)?;
            (Some(target.route.clone()), Some(file))
        }
        None => (None, None),
    };
    let applied = Applied {
        preset_name: name.to_owned(),
        preset_path: path,
        backup_dir,
        autoload,
    };
    Ok((applied, file))
}

/// Backs up live settings (if not already backed up), writes and loads a named preset with
/// bypass off, and leaves autoload untouched (for temporary verification benchmarks).
///
/// Waits briefly after `easyeffects -l` so EasyEffects finishes reconfiguring plugins (and, for
/// FIR presets, loading the `.irs` kernel into `zita-convolver` and relinking PipeWire) before
/// the verification sweep starts.
///
/// # Errors
///
/// Fails if backup, preset write, or EasyEffects CLI loading fails.
pub fn load_temporary(eq: &EqSet, name: &str, backup_parent: &Path) -> Result<Applied> {
    let backup_dir = ensure_backup_dir(backup_parent)?;
    let path = write_named_preset(eq, name)?;
    reload_preset(name)?;
    let settle = if eq.is_fir() {
        Duration::from_millis(600)
    } else {
        Duration::from_millis(300)
    };
    std::thread::sleep(settle);
    Ok(Applied {
        preset_name: name.to_owned(),
        preset_path: path,
        backup_dir,
        autoload: None,
    })
}

/// Every `key=value` called `key` in an EasyEffects settings file, in any section.
fn settings_values(text: &str, key: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='))
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .collect()
}

/// The files in `dir` ending in `.<ext>`, as `(name without the extension, path)`, sorted.
fn files_with_extension(dir: &Path, ext: &str) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension()? != ext || !path.is_file() {
                return None;
            }
            Some((path.file_stem()?.to_str()?.to_owned(), path))
        })
        .collect();
    found.sort();
    found
}

/// The presets EasyEffects relies on, by name, from its files under `config` and `data`:
/// the output preset it loaded last, its fallback for autoloading, and the presets it loads
/// automatically for outputs.
fn presets_in_use(config: &Path, data: &Path) -> Vec<String> {
    let settings = fs::read_to_string(config.join("db/easyeffectsrc")).unwrap_or_default();
    let mut names: Vec<String> = ["lastLoadedOutputPreset", "outputAutoloadingFallbackPreset"]
        .iter()
        .flat_map(|key| settings_values(&settings, key))
        .collect();
    for (_, path) in files_with_extension(&data.join("autoload/output"), "json") {
        let text = fs::read_to_string(&path).unwrap_or_default();
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(name) = v["preset-name"].as_str()
        {
            names.push(name.to_owned());
        }
    }
    names
}

/// The output presets under `data`, by name.
#[must_use]
pub fn preset_names(data: &Path) -> Vec<String> {
    files_with_extension(&data.join("output"), "json")
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// The convolver kernels EasyEffects relies on, by name: the one its convolver has loaded
/// now (under `config`), and every one a preset under `data` loads, except the output presets
/// named in `gone` (CorrectSound names a FIR preset's kernel after the preset; a preset of
/// the user's may load one of them too).
fn kernels_in_use(config: &Path, data: &Path, gone: &[String]) -> Vec<String> {
    let live = fs::read_to_string(config.join("db/convolverrc")).unwrap_or_default();
    let mut names = settings_values(&live, "kernelName");
    for kind in ["output", "input"] {
        for (preset, path) in files_with_extension(&data.join(kind), "json") {
            if kind == "output" && gone.contains(&preset) {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap_or_default();
            let Ok(preset) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let plugins = preset[kind].as_object().into_iter().flatten();
            names.extend(plugins.filter_map(|(_, plugin)| {
                if let Some(name) = plugin["kernel-name"].as_str() {
                    return Some(name.to_owned());
                }
                // Older EasyEffects named the kernel by its path.
                let path = Path::new(plugin["kernel-path"].as_str()?);
                Some(path.file_stem()?.to_str()?.to_owned())
            }));
        }
    }
    names
}

/// CorrectSound's convolver kernels under `data` that nothing would load once the output
/// presets in `gone` are deleted, by name.
fn unused_kernels(config: &Path, data: &Path, gone: &[String]) -> Vec<String> {
    let in_use = kernels_in_use(config, data, gone);
    files_with_extension(&data.join("irs"), "irs")
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| preset_name::is_own(name) && !in_use.contains(name))
        .collect()
}

/// Sorts CorrectSound's output presets ([`preset_name::is_own`]) under `data`, deleting
/// nothing: those that EasyEffects relies on ([`presets_in_use`]) or that `keep` names (ones
/// in use that only the caller knows of) are kept, the rest are listed to be deleted, with
/// CorrectSound's kernels that no other preset loads. The user's own presets and kernels are
/// never listed.
pub fn unused_presets(config: &Path, data: &Path, keep: &[String]) -> PresetCleanup {
    let mut in_use = presets_in_use(config, data);
    in_use.extend(keep.iter().cloned());
    let mut found = PresetCleanup::default();
    for name in preset_names(data) {
        if !preset_name::is_own(&name) {
            continue;
        }
        if in_use.contains(&name) {
            found.kept.push(name);
        } else {
            found.deleted.push(name);
        }
    }
    found.filter_files = unused_kernels(config, data, &found.deleted);
    found
}

/// Deletes the presets and kernels `agreed` lists (from [`unused_presets`]) that
/// [`unused_presets`] still lists now: one that has come into use since stays. Nothing else
/// is deleted.
///
/// # Errors
///
/// Fails if a preset or kernel cannot be removed.
pub fn delete_unused_presets(
    config: &Path,
    data: &Path,
    keep: &[String],
    agreed: &PresetCleanup,
) -> Result<PresetCleanup> {
    let mut done = unused_presets(config, data, keep);
    done.deleted.retain(|name| agreed.deleted.contains(name));
    // Again for the presets actually going: a kernel one that stays loads stays too.
    done.filter_files = unused_kernels(config, data, &done.deleted);
    done.filter_files
        .retain(|name| agreed.filter_files.contains(name));
    let remove = |path: PathBuf| {
        fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))
    };
    for name in &done.deleted {
        remove(data.join("output").join(format!("{name}.json")))?;
    }
    for name in &done.filter_files {
        remove(data.join("irs").join(format!("{name}.irs")))?;
    }
    Ok(done)
}

/// Parsed EasyEffects configuration relevant to multi-output routing and preset fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSettings {
    pub use_default_output: bool,
    pub configured_output: Option<String>,
    pub process_all_outputs: bool,
    pub uses_fallback: bool,
    pub fallback_preset: Option<String>,
    pub last_loaded_preset: Option<String>,
    pub flat_preset_ok: bool,
}

impl HostSettings {
    /// Reads EasyEffects' `easyeffectsrc` under `config` and checks `Flat.json` under `data`.
    #[must_use]
    pub fn load(config: &Path, data: &Path) -> Self {
        let text = fs::read_to_string(config.join("db/easyeffectsrc")).unwrap_or_default();
        let mut use_default_output = true;
        let mut configured_output = None;
        let mut process_all_outputs = true;
        let mut uses_fallback = false;
        let mut fallback_preset = None;
        let mut last_loaded_preset = None;
        let mut section = "";
        for raw in text.lines() {
            let line = raw.trim();
            if line.starts_with('[') && line.ends_with(']') {
                section = line;
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let (k, v) = (k.trim(), v.trim());
            match (section, k) {
                ("[StreamOutputs]", "useDefaultOutputDevice") => {
                    use_default_output = !matches!(v.to_ascii_lowercase().as_str(), "false" | "0");
                }
                ("[StreamOutputs]", "outputDevice") if !v.is_empty() => {
                    configured_output = Some(v.to_owned());
                }
                ("[EffectsPipelines]", "processAllOutputs") => {
                    process_all_outputs = !matches!(v.to_ascii_lowercase().as_str(), "false" | "0");
                }
                ("[Window]", "outputAutoloadingUsesFallback") => {
                    uses_fallback = matches!(v.to_ascii_lowercase().as_str(), "true" | "1");
                }
                ("[Window]", "outputAutoloadingFallbackPreset") if !v.is_empty() => {
                    fallback_preset = Some(v.to_owned());
                }
                ("[Presets]", "lastLoadedOutputPreset") if !v.is_empty() => {
                    last_loaded_preset = Some(v.to_owned());
                }
                _ => {}
            }
        }
        let flat_preset_ok = fs::read_to_string(
            data.join("output")
                .join(format!("{}.json", preset_name::FLAT)),
        )
        .is_ok_and(|t| is_flat_passthrough_json(&t));
        Self {
            use_default_output,
            configured_output,
            process_all_outputs,
            uses_fallback,
            fallback_preset,
            last_loaded_preset,
            flat_preset_ok,
        }
    }

    /// True when `easyeffectsrc` itself already has multi-output tracking and `Flat` fallback.
    #[must_use]
    pub fn rc_is_ready(&self) -> bool {
        self.use_default_output
            && self.process_all_outputs
            && self.uses_fallback
            && self.fallback_preset.as_deref() == Some(preset_name::FLAT)
    }
}

fn is_flat_passthrough_json(text: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let Some(output) = v.get("output").and_then(serde_json::Value::as_object) else {
        return false;
    };
    match output
        .get("plugins_order")
        .and_then(serde_json::Value::as_array)
    {
        Some(order) => order.is_empty(),
        None => !output
            .keys()
            .any(|k| k != "blocklist" && k != "plugins_order"),
    }
}

/// Evaluates whether EasyEffects and PipeWire's default sink are ready for per-output EQ.
#[must_use]
pub fn host_status(
    settings: &HostSettings,
    default_sink: Option<&str>,
    sinks: &[Device],
) -> EqHostStatus {
    let sink_label = |name: &str| -> String {
        sinks
            .iter()
            .find(|s| s.name == name && !s.description.is_empty())
            .map_or_else(|| name.to_owned(), |s| s.description.clone())
    };
    let follow_detail = if settings.use_default_output {
        "on (follows the active output device)".to_owned()
    } else if let Some(dev) = &settings.configured_output {
        format!("off (pinned to {})", sink_label(dev))
    } else {
        "off (Use Default disabled)".to_owned()
    };
    let streams_detail = if settings.process_all_outputs {
        "on (routes application audio through EasyEffects)".to_owned()
    } else {
        "off (new streams bypass EasyEffects)".to_owned()
    };
    let fallback_ok = settings.uses_fallback
        && settings.fallback_preset.as_deref() == Some(preset_name::FLAT)
        && settings.flat_preset_ok;
    let fallback_detail = if fallback_ok {
        "Flat (clean pass-through for outputs without EQ)".to_owned()
    } else if !settings.flat_preset_ok {
        "Flat pass-through preset is missing".to_owned()
    } else if !settings.uses_fallback {
        "off (uncalibrated outputs keep the previous EQ)".to_owned()
    } else {
        format!(
            "set to {} instead of Flat",
            settings.fallback_preset.as_deref().unwrap_or("none")
        )
    };
    let default_is_ee = default_sink == Some(super::EASYEFFECTS_SINK);
    let default_detail = if default_is_ee {
        "EasyEffects virtual sink (select a physical output so per-output switching works)"
            .to_owned()
    } else if let Some(name) = default_sink {
        sink_label(name)
    } else {
        "none detected".to_owned()
    };
    let checks = vec![
        HostCheck {
            label: "Follow system output".into(),
            detail: follow_detail,
            ok: settings.use_default_output,
        },
        HostCheck {
            label: "Process app streams".into(),
            detail: streams_detail,
            ok: settings.process_all_outputs,
        },
        HostCheck {
            label: "Fallback preset".into(),
            detail: fallback_detail,
            ok: fallback_ok,
        },
        HostCheck {
            label: "System default output".into(),
            detail: default_detail,
            ok: !default_is_ee,
        },
    ];
    let ready = checks.iter().all(|c| c.ok);
    EqHostStatus { ready, checks }
}

/// Ensures `output/Flat.json` exists and has no active plugins, backing up any custom
/// non-empty `Flat.json` into `backup_dir` first. Returns true when the file was written.
pub fn ensure_flat_preset(data: &Path, backup_dir: &Path) -> Result<bool> {
    let dir = data.join("output");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("{}.json", preset_name::FLAT));
    if let Ok(existing) = fs::read_to_string(&path) {
        if is_flat_passthrough_json(&existing) {
            return Ok(false);
        }
        let saved = backup_dir.join("Flat.json.bak");
        if !saved.exists() {
            fs::create_dir_all(backup_dir)?;
            fs::copy(&path, &saved).with_context(|| format!("backing up {}", path.display()))?;
        }
    }
    let json = serde_json::to_string_pretty(&easyeffects_flat_preset())?;
    fs::write(&path, json).with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

/// Rewrites `easyeffectsrc` text so multi-output tracking, automatic stream capture, and the
/// `Flat` fallback preset are enabled, keeping all other sections and keys intact.
#[must_use]
pub fn rewrite_easyeffectsrc_for_multi_output(text: &str) -> String {
    let mut sections: Vec<(Option<String>, Vec<String>)> = Vec::new();
    let mut current_header: Option<String> = None;
    let mut current_lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if current_header.is_some() || !current_lines.is_empty() {
                sections.push((current_header.take(), std::mem::take(&mut current_lines)));
            }
            current_header = Some(trimmed.to_owned());
        } else {
            current_lines.push(raw.to_owned());
        }
    }
    if current_header.is_some() || !current_lines.is_empty() {
        sections.push((current_header, current_lines));
    }

    let upsert = |lines: &mut Vec<String>, key: &str, value: &str| {
        let mut replaced = false;
        lines.retain_mut(|line| {
            let matches = line
                .trim()
                .split_once('=')
                .is_some_and(|(k, _)| k.trim() == key);
            if matches {
                if !replaced {
                    *line = format!("{key}={value}");
                    replaced = true;
                    true
                } else {
                    false
                }
            } else {
                true
            }
        });
        if !replaced {
            let mut pos = lines.len();
            while pos > 0 && lines[pos - 1].trim().is_empty() {
                pos -= 1;
            }
            lines.insert(pos, format!("{key}={value}"));
        }
    };

    let ensure_section =
        |sections: &mut Vec<(Option<String>, Vec<String>)>, header: &str| -> usize {
            if let Some(i) = sections
                .iter()
                .position(|(h, _)| h.as_deref() == Some(header))
            {
                i
            } else {
                if let Some((_, last_lines)) = sections.last_mut()
                    && last_lines.last().is_some_and(|l| !l.trim().is_empty())
                {
                    last_lines.push(String::new());
                }
                sections.push((Some(header.to_owned()), Vec::new()));
                sections.len() - 1
            }
        };

    let ep = ensure_section(&mut sections, "[EffectsPipelines]");
    upsert(&mut sections[ep].1, "processAllOutputs", "true");

    let so = ensure_section(&mut sections, "[StreamOutputs]");
    upsert(&mut sections[so].1, "useDefaultOutputDevice", "true");

    let win = ensure_section(&mut sections, "[Window]");
    upsert(
        &mut sections[win].1,
        "outputAutoloadingUsesFallback",
        "true",
    );
    upsert(
        &mut sections[win].1,
        "outputAutoloadingFallbackPreset",
        preset_name::FLAT,
    );

    let mut out: Vec<String> = Vec::new();
    for (header, lines) in sections {
        if let Some(h) = header {
            out.push(h);
        }
        out.extend(lines);
    }
    let joined = out.join("\n");
    let trimmed = joined.trim_end();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}\n")
    }
}

fn active_systemd_unit() -> Option<&'static str> {
    const UNITS: [&str; 2] = [
        "app-com.github.wwmm.easyeffects@autostart.service",
        "easyeffects.service",
    ];
    UNITS.into_iter().find(|unit| {
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn stop_for_settings_update() -> Option<&'static str> {
    if let Some(unit) = active_systemd_unit() {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else if running() {
        let _ = cli(&["-q"]);
    } else {
        return None;
    }
    let start = std::time::Instant::now();
    while running() && start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(50));
    }
    if running() {
        let _ = Command::new("pkill")
            .args(["-TERM", "-x", "easyeffects"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let wait = std::time::Instant::now();
        while running() && wait.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    None
}

fn spawn_service_process(flag: &str) -> Result<std::process::Child> {
    let mut cmd = Command::new("easyeffects");
    if flag == "--service-mode" {
        cmd.args(["--hide-window", "--service-mode"]);
    } else {
        cmd.arg(flag);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if std::env::var_os("QT_QPA_PLATFORM").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var_os("DISPLAY").is_none()
    {
        cmd.env("QT_QPA_PLATFORM", "offscreen");
    }
    cmd.spawn()
        .context("starting easyeffects background service")
}

fn start_service(unit_hint: Option<&str>) -> Result<()> {
    let unit_started = unit_hint
        .into_iter()
        .chain([
            "app-com.github.wwmm.easyeffects@autostart.service",
            "easyeffects.service",
        ])
        .any(|unit| {
            Command::new("systemctl")
                .args(["--user", "start", unit])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        });
    if !unit_started {
        let mut child = spawn_service_process("--service-mode")?;
        std::thread::sleep(Duration::from_millis(350));
        if child.try_wait()?.is_some() && !running() {
            let _ = spawn_service_process("--gapplication-service")?;
        }
    }
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        if running()
            && super::pipewire::Dump::load()
                .ok()
                .is_some_and(|d| d.easyeffects_running())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    Ok(())
}

/// Ensures EasyEffects has a `Flat` pass-through fallback preset, tracks the system default
/// output, processes app streams, and (when `fix_default_sink` is given while PipeWire's
/// default output is `easyeffects_sink`) switches PipeWire's default output to `fix_default_sink`.
///
/// Backs up EasyEffects' `db/` into `backup_parent` before modifying any file.
///
/// # Errors
///
/// Fails if files cannot be backed up or written, or PipeWire/EasyEffects fails to restart.
pub fn ensure_multi_output_setup(
    backup_parent: &Path,
    fix_default_sink: Option<&Device>,
    start_if_stopped: bool,
) -> Result<Vec<String>> {
    let config = config_dir();
    let data = data_dir();
    let backup_dir = ensure_backup_dir(backup_parent)?;
    let mut actions = Vec::new();

    if ensure_flat_preset(&data, &backup_dir)? {
        actions.push("created Flat pass-through preset".into());
    }

    let before_settings = HostSettings::load(&config, &data);
    let need_rc = !before_settings.rc_is_ready();
    let was_running = running();
    let active_unit = active_systemd_unit();

    if need_rc && was_running {
        let _ = stop_for_settings_update();
    }

    if need_rc {
        let db_dir = config.join("db");
        fs::create_dir_all(&db_dir).with_context(|| format!("creating {}", db_dir.display()))?;
        let rc_path = db_dir.join("easyeffectsrc");
        let post_stop_text = fs::read_to_string(&rc_path).unwrap_or_default();
        let updated = rewrite_easyeffectsrc_for_multi_output(&post_stop_text);
        fs::write(&rc_path, updated).with_context(|| format!("writing {}", rc_path.display()))?;
        actions.push("enabled Use Default, Process All Outputs, and Flat fallback".into());
    }

    if let Some(sink) = fix_default_sink {
        let default_is_ee = super::pipewire::Dump::load()
            .ok()
            .and_then(|d| d.default_sink())
            .as_deref()
            == Some(super::EASYEFFECTS_SINK);
        if default_is_ee {
            super::run("wpctl", &["set-default", &sink.id])?;
            actions.push(format!("set system default output to {}", sink.description));
        }
    }

    if (need_rc && was_running) || (!was_running && start_if_stopped) {
        start_service(active_unit)?;
        if !was_running {
            actions.push("started EasyEffects background service".into());
        }
    }

    Ok(actions)
}

/// Summarizes an EasyEffects output preset JSON file in plain words.
#[must_use]
pub fn summarize_preset(name: &str, json_text: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json_text) else {
        return "Output preset".into();
    };
    let Some(output) = v.get("output").and_then(serde_json::Value::as_object) else {
        return "Output preset".into();
    };
    let plugins: Vec<&str> = match output
        .get("plugins_order")
        .and_then(serde_json::Value::as_array)
    {
        Some(arr) => arr.iter().filter_map(serde_json::Value::as_str).collect(),
        None => output
            .keys()
            .map(String::as_str)
            .filter(|&k| k != "blocklist" && k != "plugins_order")
            .collect(),
    };
    if plugins.is_empty() {
        return "Pass-through (no effects)".into();
    }
    if plugins == ["convolver#0"]
        && let Some(conv) = output.get("convolver#0")
    {
        let kernel = conv["kernel-name"]
            .as_str()
            .or_else(|| {
                conv["kernel-path"]
                    .as_str()
                    .and_then(|p| Path::new(p).file_stem()?.to_str())
            })
            .unwrap_or("");
        return if kernel.is_empty() || kernel == name {
            "FIR convolver".into()
        } else {
            format!("FIR convolver (kernel: {kernel})")
        };
    }
    if plugins == ["equalizer#0"]
        && let Some(eq) = output.get("equalizer#0")
    {
        let count_bands = |side: &str| -> usize {
            eq.get(side)
                .and_then(serde_json::Value::as_object)
                .map_or(0, |bands| {
                    bands
                        .values()
                        .filter(|b| {
                            b["type"].as_str().is_some_and(|t| t != "Off")
                                && !b["mute"].as_bool().unwrap_or(false)
                        })
                        .count()
                })
        };
        let (l, r) = (count_bands("left"), count_bands("right"));
        let preamp = eq["input-gain"].as_f64().unwrap_or(0.0);
        if l > 0 || r > 0 {
            return format!("Parametric EQ ({l}L / {r}R filters, {preamp:+.1} dB preamp)");
        }
        return "Parametric EQ".into();
    }
    let clean: Vec<String> = plugins
        .into_iter()
        .map(|p| p.split('#').next().unwrap_or(p).replace('_', " "))
        .collect();
    format!("Effects: {}", clean.join(", "))
}

/// Reads all output presets and autoload rules from `config` and `data`.
#[must_use]
pub fn catalog(
    config: &Path,
    data: &Path,
    status: EqHostStatus,
    active_override: Option<&str>,
) -> PresetCatalog {
    let settings = HostSettings::load(config, data);
    let active_name = active_override
        .map(str::to_owned)
        .or(settings.last_loaded_preset);
    let fallback_name = settings
        .uses_fallback
        .then_some(settings.fallback_preset)
        .flatten();

    let mut autoload_by_preset: std::collections::BTreeMap<String, Vec<PresetAutoload>> =
        std::collections::BTreeMap::new();
    for (_, path) in files_with_extension(&data.join("autoload/output"), "json") {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(preset) = v["preset-name"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let entry = PresetAutoload {
            device: v["device"].as_str().unwrap_or_default().to_owned(),
            description: v["device-description"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            route: v["device-profile"].as_str().unwrap_or_default().to_owned(),
        };
        autoload_by_preset
            .entry(preset.to_owned())
            .or_default()
            .push(entry);
    }

    let mut presets: Vec<PresetEntry> = files_with_extension(&data.join("output"), "json")
        .into_iter()
        .map(|(name, path)| {
            let text = fs::read_to_string(&path).unwrap_or_default();
            let summary = summarize_preset(&name, &text);
            let mut autoloads = autoload_by_preset.remove(&name).unwrap_or_default();
            autoloads.sort_by(|a, b| {
                a.description
                    .cmp(&b.description)
                    .then_with(|| a.route.cmp(&b.route))
            });
            PresetEntry {
                active: active_name.as_deref() == Some(name.as_str()),
                is_fallback: fallback_name.as_deref() == Some(name.as_str()),
                summary,
                autoloads,
                name,
            }
        })
        .collect();

    presets.sort_by(|a, b| {
        let a_flat = a.name == preset_name::FLAT;
        let b_flat = b.name == preset_name::FLAT;
        b_flat.cmp(&a_flat).then_with(|| a.name.cmp(&b.name))
    });

    PresetCatalog { status, presets }
}

/// Finds a previously saved route/profile name for `device_name` in `autoload/output`, if one
/// already exists on disk (fallback when the port is not reported live).
#[must_use]
pub fn existing_route_for_device(data: &Path, device_name: &str) -> Option<String> {
    for (_, path) in files_with_extension(&data.join("autoload/output"), "json") {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if v["device"].as_str() == Some(device_name)
            && let Some(route) = v["device-profile"].as_str().filter(|r| !r.is_empty())
        {
            return Some(route.to_owned());
        }
    }
    None
}

/// Assigns `preset` as the autoload preset for `target` under `data`.
///
/// # Errors
///
/// Fails if `preset` does not exist or the autoload file cannot be written.
pub fn assign_autoload(data: &Path, preset: &str, target: &AutoloadTarget) -> Result<()> {
    let preset_path = data.join("output").join(format!("{preset}.json"));
    if !preset_path.is_file() {
        bail!("preset {preset} does not exist");
    }
    let dir = data.join("autoload/output");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = autoload_path(&dir, target);
    let json = serde_json::json!({
        "device": target.device,
        "device-description": target.description,
        "device-profile": target.route,
        "preset-name": preset,
    });
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    fs::write(&path, serde_json::to_string_pretty(&json)?)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Removes autoload files under `data` that point to `preset` (for `sink` only if `sink`
/// matches one of `preset`'s autoload rules, otherwise all rules pointing to `preset`).
///
/// # Errors
///
/// Fails if an autoload file cannot be removed.
pub fn clear_autoload(data: &Path, preset: &str, sink: Option<&Device>) -> Result<usize> {
    let mut matching: Vec<(PathBuf, String)> = Vec::new();
    for (_, path) in files_with_extension(&data.join("autoload/output"), "json") {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if v["preset-name"].as_str() == Some(preset) {
            let device = v["device"].as_str().unwrap_or_default().to_owned();
            matching.push((path, device));
        }
    }
    let filter_to_sink = sink.is_some_and(|s| matching.iter().any(|(_, d)| d == &s.name));
    let mut removed = 0usize;
    for (path, device) in matching {
        if filter_to_sink && sink.is_some_and(|s| s.name != device) {
            continue;
        }
        fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        removed += 1;
    }
    Ok(removed)
}

/// Deletes output preset `name`, any autoload rules pointing to it, and any CorrectSound FIR
/// kernel file that no remaining preset uses. Refuses to delete `Flat` while it is the active
/// fallback preset. Returns deleted `.irs` kernel names.
///
/// # Errors
///
/// Fails if `name` is the active `Flat` fallback, does not exist, or removal fails.
pub fn delete_single_preset(config: &Path, data: &Path, name: &str) -> Result<Vec<String>> {
    let settings = HostSettings::load(config, data);
    if name == preset_name::FLAT
        && settings.uses_fallback
        && settings.fallback_preset.as_deref() == Some(preset_name::FLAT)
    {
        bail!(
            "{} is the active pass-through fallback for outputs without EQ and cannot be deleted",
            preset_name::FLAT
        );
    }
    let preset_path = data.join("output").join(format!("{name}.json"));
    if !preset_path.is_file() {
        bail!("preset {name} does not exist");
    }
    let _ = clear_autoload(data, name, None)?;
    let gone = [name.to_owned()];
    // Only remove kernels owned by CorrectSound that no remaining preset references.
    let live_convolver = fs::read_to_string(config.join("db/convolverrc")).unwrap_or_default();
    let mut still_used = Vec::new();
    for kind in ["output", "input"] {
        for (preset, path) in files_with_extension(&data.join(kind), "json") {
            if kind == "output" && gone.contains(&preset) {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap_or_default();
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let plugins = v[kind].as_object().into_iter().flatten();
            still_used.extend(plugins.filter_map(|(_, plugin)| {
                if let Some(k) = plugin["kernel-name"].as_str() {
                    return Some(k.to_owned());
                }
                let p = Path::new(plugin["kernel-path"].as_str()?);
                Some(p.file_stem()?.to_str()?.to_owned())
            }));
        }
    }
    let preset_text = fs::read_to_string(&preset_path).unwrap_or_default();
    let mut candidate_kernels = Vec::new();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&preset_text) {
        for (_, plugin) in v["output"].as_object().into_iter().flatten() {
            if let Some(k) = plugin["kernel-name"].as_str() {
                candidate_kernels.push(k.to_owned());
            } else if let Some(k) = plugin["kernel-path"]
                .as_str()
                .and_then(|p| Path::new(p).file_stem()?.to_str())
            {
                candidate_kernels.push(k.to_owned());
            }
        }
    }
    if preset_name::is_own(name) && !candidate_kernels.iter().any(|k| k == name) {
        candidate_kernels.push(name.to_owned());
    }
    let live_kernels = settings_values(&live_convolver, "kernelName");
    fs::remove_file(&preset_path).with_context(|| format!("deleting {}", preset_path.display()))?;

    let mut deleted_kernels = Vec::new();
    for kernel in candidate_kernels {
        if !preset_name::is_own(&kernel) || still_used.contains(&kernel) {
            continue;
        }
        // If `kernel == name`, deleting the preset itself releases it even if it was the last
        // loaded kernel in convolverrc.
        if kernel != name && live_kernels.contains(&kernel) {
            continue;
        }
        let irs_path = data.join("irs").join(format!("{kernel}.irs"));
        if irs_path.is_file() {
            fs::remove_file(&irs_path)
                .with_context(|| format!("deleting {}", irs_path.display()))?;
            deleted_kernels.push(kernel);
        }
    }
    Ok(deleted_kernels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autoload_file_matches_easyeffects_naming_and_keeps_a_backup() {
        let root =
            std::env::temp_dir().join(format!("correctsound-autoload-{}", std::process::id()));
        let (dir, backup) = (root.join("autoload/output"), root.join("backup"));
        let target = AutoloadTarget {
            device: "alsa_output.pci-0000_c1_00.1.HiFi__HDMI4__sink".into(),
            description: "HDMI 4".into(),
            route: "HDMI / DisplayPort 4 Output".into(),
        };
        let read = |p: &Path| -> serde_json::Value {
            serde_json::from_str(&fs::read_to_string(p).expect("read")).expect("json")
        };
        // Pre-existing autoload file before CorrectSound first applies.
        fs::create_dir_all(&dir).expect("autoload dir");
        let existing_path = autoload_path(&dir, &target);
        fs::write(&existing_path, r#"{"preset-name": "UserPreset"}"#).expect("pre-existing");
        let first =
            set_autoload(&dir, &target, "CoSo-001-13112026", &backup, None).expect("written");
        assert!(first.had_original);
        assert_eq!(
            first.path.file_name().and_then(|n| n.to_str()),
            Some("alsa_output.pci-0000_c1_00.1.HiFi__HDMI4__sink:HDMI _ DisplayPort 4 Output.json")
        );
        assert_eq!(read(&first.path)["preset-name"], "CoSo-001-13112026");
        assert_eq!(
            read(&first.path)["device-profile"],
            "HDMI / DisplayPort 4 Output"
        );
        // Subsequent applies keep the pre-existing file as the backup.
        let second = set_autoload(&dir, &target, "CoSo-002-13112026", &backup, Some(&first))
            .expect("written");
        assert!(second.had_original);
        assert_eq!(read(&second.path)["preset-name"], "CoSo-002-13112026");
        let saved = backup
            .join("autoload-output")
            .join(first.path.file_name().expect("name"));
        assert_eq!(read(&saved)["preset-name"], "UserPreset");
        // Rolling back puts the pre-existing file back.
        restore_autoload(&second, &backup).expect("restored");
        assert_eq!(read(&first.path)["preset-name"], "UserPreset");
        // Where there was no file before, even after applying twice, rolling back removes
        // CorrectSound's file rather than backing up CoSo-004 and restoring it.
        let other = AutoloadTarget {
            device: "alsa_output.usb-speakers".into(),
            description: "USB speakers".into(),
            route: "Analog Output".into(),
        };
        let fresh = root.join("fresh-backup");
        let first = set_autoload(&dir, &other, "CoSo-004-13112026", &fresh, None).expect("written");
        assert!(!first.had_original);
        let second =
            set_autoload(&dir, &other, "CoSo-005-13112026", &fresh, Some(&first)).expect("written");
        assert!(!second.had_original);
        assert!(
            !fresh
                .join("autoload-output")
                .join(first.path.file_name().expect("name"))
                .exists(),
            "second apply must not back up CorrectSound's own autoload file"
        );
        restore_autoload(&second, &fresh).expect("restored");
        assert!(!second.path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unused_presets_are_listed_first_and_only_the_agreed_ones_are_deleted() {
        let root =
            std::env::temp_dir().join(format!("correctsound-cleanup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (config, data) = (root.join("config"), root.join("data"));
        let write = |path: PathBuf, text: &str| {
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(path, text).expect("write");
        };
        let fir = |kernel: &str| easyeffects_convolver_preset(kernel).to_string();
        // Installed now: loaded, its kernel in the convolver, loaded automatically for one
        // output (an older preset is for another).
        let installed = "CS-02-261202-04-MinPhaseFIR-Natural";
        write(
            config.join("db/easyeffectsrc"),
            &format!(
                "[Presets]\nlastLoadedOutputPreset={installed}\n\n\
                 [Window]\noutputAutoloadingFallbackPreset=CoSo-001-13112026\n"
            ),
        );
        write(
            config.join("db/convolverrc"),
            &format!("[convolver#0]\nkernelName={installed}\n"),
        );
        write(
            data.join("autoload/output/sim_output:Analog Output.json"),
            &format!(r#"{{"preset-name": "{installed}"}}"#),
        );
        write(
            data.join("autoload/output/sim_output:HDMI.json"),
            r#"{"preset-name": "CoSo-005-23112026"}"#,
        );
        let output = data.join("output");
        write(output.join(format!("{installed}.json")), &fir(installed));
        // Installed with it, an earlier install, and what listening and verifying left.
        write(output.join("CS-02-261202-01-GentlePEQ-Natural.json"), "{}");
        write(output.join("CS-01-261201-02-TightPEQ-Natural.json"), "{}");
        write(output.join("CS-Listen-00-Raw.json"), "{}");
        write(
            output.join("CS-Verify-04-MinPhaseFIR.json"),
            &fir("CS-Verify-04-MinPhaseFIR"),
        );
        // Earlier versions' names; the second is what a roll-back loads again.
        write(output.join("CoSo-004-20112026.json"), "{}");
        write(output.join("CoSo-005-23112026.json"), "{}");
        write(
            output.join("CoSo-007-27112026.json"),
            &fir("CoSo-007-27112026"),
        );
        // The user's own: one loads a kernel CorrectSound made, two only look like ours.
        write(output.join("Music.json"), &fir("CoSo-003-01112026"));
        write(output.join("CoSoMine.json"), "{}");
        write(output.join("CS-Rock.json"), "{}");
        let irs = data.join("irs");
        for kernel in [
            installed,
            "CS-Verify-04-MinPhaseFIR",
            "CoSo-003-01112026",
            "CoSo-007-27112026",
            "CoSo-Try-mixed-fir",
            "Room",
        ] {
            write(irs.join(format!("{kernel}.irs")), "RIFF");
        }

        let left = |dir: &Path, ext: &str| -> Vec<String> {
            files_with_extension(dir, ext)
                .into_iter()
                .map(|(n, _)| n)
                .collect()
        };
        let (presets_before, kernels_before) = (left(&output, "json"), left(&irs, "irs"));

        let keep = ["CoSo-007-27112026".to_owned()];
        let found = unused_presets(&config, &data, &keep);
        assert_eq!(
            found.deleted,
            [
                "CS-01-261201-02-TightPEQ-Natural",
                "CS-02-261202-01-GentlePEQ-Natural",
                "CS-Listen-00-Raw",
                "CS-Verify-04-MinPhaseFIR",
                "CoSo-004-20112026"
            ]
        );
        // One a preset to delete loads, and one nothing loads.
        assert_eq!(
            found.filter_files,
            ["CS-Verify-04-MinPhaseFIR", "CoSo-Try-mixed-fir"]
        );
        // Loaded and loaded automatically, loaded automatically, and the caller's.
        assert_eq!(
            found.kept,
            [installed, "CoSo-005-23112026", "CoSo-007-27112026"]
        );
        assert_eq!(
            left(&output, "json"),
            presets_before,
            "listing deletes nothing"
        );
        assert_eq!(left(&irs, "irs"), kernels_before);

        // While the user reads the list, one preset comes into use and another run of the app
        // installs a preset: neither is deleted.
        write(
            data.join("autoload/output/sim_output:Headphones.json"),
            r#"{"preset-name": "CS-Verify-04-MinPhaseFIR"}"#,
        );
        write(output.join("CS-03-261202-01-GentlePEQ-Natural.json"), "{}");
        let done = delete_unused_presets(&config, &data, &keep, &found).expect("deleted");
        assert_eq!(
            done.deleted,
            [
                "CS-01-261201-02-TightPEQ-Natural",
                "CS-02-261202-01-GentlePEQ-Natural",
                "CS-Listen-00-Raw",
                "CoSo-004-20112026"
            ]
        );
        assert_eq!(done.filter_files, ["CoSo-Try-mixed-fir"]);
        assert_eq!(
            left(&output, "json"),
            [
                installed,
                "CS-03-261202-01-GentlePEQ-Natural",
                "CS-Rock",
                "CS-Verify-04-MinPhaseFIR",
                "CoSo-005-23112026",
                "CoSo-007-27112026",
                "CoSoMine",
                "Music"
            ]
        );
        // The kernels the remaining presets and the live convolver load stay.
        assert_eq!(
            left(&irs, "irs"),
            [
                installed,
                "CS-Verify-04-MinPhaseFIR",
                "CoSo-003-01112026",
                "CoSo-007-27112026",
                "Room"
            ]
        );
        // Once the caller stops keeping it, the next listing offers it too, with its kernel.
        let again = unused_presets(&config, &data, &[]);
        assert_eq!(
            again.deleted,
            ["CS-03-261202-01-GentlePEQ-Natural", "CoSo-007-27112026"]
        );
        assert_eq!(again.filter_files, ["CoSo-007-27112026"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_with_timeout_drains_large_stdout_and_enforces_timeout() {
        // Larger than Linux's 64 KiB pipe buffer: would deadlock if stdout were read only
        // after the child exited.
        let mut big = Command::new("sh");
        big.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'a'",
        ]);
        let out = run_with_timeout(big, Duration::from_secs(5), "big-output").expect("drained");
        assert_eq!(out.len(), 128 * 1024);

        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 5"]);
        let err = run_with_timeout(slow, Duration::from_millis(120), "slow-cmd")
            .expect_err("must time out");
        assert!(err.to_string().contains("timed out"), "{err:#}");
    }

    #[test]
    fn multi_output_rewrite_and_catalog_manage_flat_autoload_and_deletion() {
        let root =
            std::env::temp_dir().join(format!("correctsound-catalog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (config, data, backup) = (root.join("config"), root.join("data"), root.join("backup"));
        fs::create_dir_all(config.join("db")).expect("db dir");
        fs::write(
            config.join("db/easyeffectsrc"),
            "[EffectsPipelines]\nprocessAllOutputs=false\n\n\
             [Presets]\nlastLoadedOutputPreset=CoSo-010-02122026-MixedPhaseFIR-Natural\n\n\
             [StreamOutputs]\noutputDevice=alsa_output.hdmi\nuseDefaultOutputDevice=false\n\n\
             [Window]\noutputAutoloadingFallbackPreset=CoSo-001-13112026\nwidth=630\n",
        )
        .expect("initial rc");

        let hdmi = Device {
            id: "105".into(),
            name: "alsa_output.hdmi".into(),
            description: "Dell HDMI".into(),
            stereo: true,
        };
        let sinks = [hdmi.clone()];
        let initial = HostSettings::load(&config, &data);
        assert!(!initial.use_default_output);
        assert!(!initial.process_all_outputs);
        assert!(!initial.uses_fallback);
        assert!(!initial.flat_preset_ok);
        let st = host_status(&initial, Some("easyeffects_sink"), &sinks);
        assert!(!st.ready);
        assert!(st.checks.iter().all(|c| !c.ok), "{st:?}");

        // Ensure Flat.json and rewrite easyeffectsrc.
        assert!(ensure_flat_preset(&data, &backup).expect("flat written"));
        assert!(!ensure_flat_preset(&data, &backup).expect("idempotent"));
        let rewritten = rewrite_easyeffectsrc_for_multi_output(
            &fs::read_to_string(config.join("db/easyeffectsrc")).expect("read rc"),
        );
        fs::write(config.join("db/easyeffectsrc"), rewritten).expect("write rc");

        let after = HostSettings::load(&config, &data);
        assert!(after.rc_is_ready());
        assert!(after.flat_preset_ok);
        let ready_status = host_status(&after, Some("alsa_output.hdmi"), &sinks);
        assert!(ready_status.ready, "{ready_status:?}");

        // Populate a FIR preset and a PEQ preset, assign autoload, inspect catalog.
        let fir_name = "CoSo-010-02122026-MixedPhaseFIR-Natural";
        fs::create_dir_all(data.join("irs")).expect("irs");
        fs::write(data.join(format!("irs/{fir_name}.irs")), "RIFF").expect("irs file");
        fs::write(
            data.join(format!("output/{fir_name}.json")),
            serde_json::to_string_pretty(&easyeffects_convolver_preset(fir_name)).expect("json"),
        )
        .expect("fir preset");
        let peq_eq = crate::eq::EqSet {
            preamp_db: -3.5,
            trim_db: [0.0, 0.0],
            channels: [
                vec![crate::eq::Filter::peaking(45.0, -4.0, 6.0)],
                vec![
                    crate::eq::Filter::peaking(45.0, -4.0, 6.0),
                    crate::eq::Filter::peaking(120.0, -2.5, 4.0),
                ],
            ],
            fir: None,
        };
        let peq_name = "CS-01-261222-01-GentlePEQ-Natural";
        fs::write(
            data.join(format!("output/{peq_name}.json")),
            serde_json::to_string_pretty(&easyeffects_preset(&peq_eq)).expect("json"),
        )
        .expect("peq preset");

        let target = AutoloadTarget {
            device: hdmi.name.clone(),
            description: hdmi.description.clone(),
            route: "HDMI / DisplayPort 4 Output".into(),
        };
        assign_autoload(&data, fir_name, &target).expect("assigned");

        let cat = catalog(&config, &data, ready_status, None);
        assert_eq!(cat.presets[0].name, "Flat");
        assert!(cat.presets[0].is_fallback);
        assert_eq!(cat.presets[0].summary, "Pass-through (no effects)");
        let fir_entry = cat
            .presets
            .iter()
            .find(|p| p.name == fir_name)
            .expect("fir");
        assert!(fir_entry.active);
        assert_eq!(fir_entry.summary, "FIR convolver");
        assert_eq!(fir_entry.autoloads.len(), 1);
        let peq_entry = cat
            .presets
            .iter()
            .find(|p| p.name == peq_name)
            .expect("peq");
        assert_eq!(
            peq_entry.summary,
            "Parametric EQ (1L / 2R filters, -3.5 dB preamp)"
        );

        // Flat cannot be deleted while it is the active fallback.
        assert!(delete_single_preset(&config, &data, "Flat").is_err());

        // Deleting fir_name removes its preset file, its autoload rule, and its .irs kernel.
        let removed_irs = delete_single_preset(&config, &data, fir_name).expect("deleted fir");
        assert_eq!(removed_irs, vec![fir_name.to_owned()]);
        assert!(!data.join(format!("output/{fir_name}.json")).exists());
        assert!(!data.join(format!("irs/{fir_name}.irs")).exists());
        assert_eq!(clear_autoload(&data, fir_name, None).expect("clear"), 0);

        let _ = fs::remove_dir_all(&root);
    }
}
