//! EasyEffects control via its command line (`easyeffects -b`, `-l`) and preset files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::eq::EqSet;
use crate::eq::export::{easyeffects_convolver_preset, easyeffects_preset};
use crate::platform::preset_name;
use crate::platform::{Applied, PresetCleanup};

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
fn ensure_backup_dir(backup_parent: &Path) -> Result<PathBuf> {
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
}
