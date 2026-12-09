//! Registry of what this process changed on the desktop — headless outputs
//! it created and physical outputs it turned off — so every exit path
//! (normal return, error, Ctrl-C/SIGTERM) undoes it (TZ §4.2 "no blind
//! mode": never leave the user without a screen or with stray monitors).
//!
//! The registry is also journaled to
//! `$XDG_RUNTIME_DIR/headset-workspaces/<Hyprland instance>/<pid>`, so what
//! a killed process (SIGKILL, crash) left behind is undone by the next one:
//! see [`recover_leftovers`].

use std::path::PathBuf;
use std::sync::Mutex;

use crate::backend::{CompositorBackend, OutputName, hyprland::HyprlandBackend};

static CREATED: Mutex<Vec<OutputName>> = Mutex::new(Vec::new());
/// Set once `remove_all` runs: pipelines losing their output then is
/// expected, not an error.
static SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn shutting_down() -> bool {
    SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst)
}
static DISABLED: Mutex<Vec<OutputName>> = Mutex::new(Vec::new());
/// Audio defaults we took over: ("sink" | "source", our node, previous).
static AUDIO_DEFAULTS: Mutex<Vec<(&'static str, &'static str, String)>> = Mutex::new(Vec::new());

/// We made `ours` the default PipeWire sink / source; `previous` was.
pub fn track_audio_default(kind: &'static str, ours: &'static str, previous: String) {
    AUDIO_DEFAULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((kind, ours, previous));
}

/// Our node is gone and the default is restored (by its owner).
pub fn untrack_audio_default(ours: &str) {
    AUDIO_DEFAULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(_, o, _)| *o != ours);
}

pub fn track_disabled(name: &OutputName) {
    DISABLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(name.clone());
    journal();
}

/// Safety net for a session whose teardown got stuck: physical monitors
/// back on now (config reload), so the desktop is usable. Their owner still
/// does its own restore later (a second reload, harmless).
pub fn reenable_disabled_now() {
    let first = DISABLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .first()
        .cloned();
    if let Some(first) = first {
        match HyprlandBackend::connect().and_then(|mut b| b.set_output_enabled(&first, true)) {
            Ok(()) => tracing::warn!("session teardown is stuck: physical monitors back on"),
            Err(e) => tracing::error!("FAILED to re-enable physical monitors: {e:#}"),
        }
    }
}

/// The output is back on (restored by its owner).
pub fn untrack_disabled(name: &OutputName) {
    DISABLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|n| n != name);
    journal();
}

pub fn track(name: &OutputName) {
    CREATED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(name.clone());
    journal();
}

/// Journal directory of this Hyprland instance (output names are only
/// meaningful within it).
fn journal_dir() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let instance = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    Some(
        PathBuf::from(runtime)
            .join("headset-workspaces")
            .join(instance),
    )
}

/// Rewrites this process's journal: `created NAME` / `disabled NAME` lines.
fn journal() {
    let Some(dir) = journal_dir() else { return };
    let path = dir.join(std::process::id().to_string());
    let text: String = {
        let created = CREATED.lock().unwrap_or_else(|e| e.into_inner());
        let disabled = DISABLED.lock().unwrap_or_else(|e| e.into_inner());
        created
            .iter()
            .map(|n| format!("created {}\n", n.0))
            .chain(disabled.iter().map(|n| format!("disabled {}\n", n.0)))
            .collect()
    };
    let result = if text.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    } else {
        std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, text))
    };
    if let Err(e) = result {
        tracing::warn!("cleanup journal {}: {e}", path.display());
    }
}

/// Undoes what dead server processes left behind: removes their headless
/// outputs (Hyprland moves the workspaces to the remaining monitors) and
/// turns physical outputs they disabled back on. Call at startup.
pub fn recover_leftovers() {
    let Some(dir) = journal_dir() else { return };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let pid = entry.file_name().to_string_lossy().into_owned();
        if pid == std::process::id().to_string() || PathBuf::from("/proc").join(&pid).exists() {
            continue; // ours, or still running
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let (mut created, mut disabled) = (Vec::new(), Vec::new());
        for line in text.lines() {
            match line.split_once(' ') {
                Some(("created", n)) => created.push(OutputName(n.to_owned())),
                Some(("disabled", n)) => disabled.push(OutputName(n.to_owned())),
                _ => {}
            }
        }
        let backend = HyprlandBackend::connect();
        let current = backend.as_ref().ok().and_then(|b| b.outputs().ok());
        let Some(current) = current else {
            tracing::warn!("can't check leftovers of process {pid}: Hyprland unreachable");
            continue;
        };
        let exists = |n: &OutputName| current.iter().find(|o| o.name == *n);
        if disabled
            .iter()
            .any(|n| exists(n).is_some_and(|o| !o.enabled))
        {
            match HyprlandBackend::connect()
                .and_then(|mut b| b.set_output_enabled(&disabled[0], true))
            {
                Ok(()) => tracing::info!("re-enabled outputs left off by process {pid}"),
                Err(e) => tracing::error!("FAILED to re-enable outputs of process {pid}: {e:#}"),
            }
        }
        for n in created
            .iter()
            .filter(|n| exists(n).is_some_and(|o| o.virtual_output))
        {
            tracing::info!("{} was left behind by process {pid}", n.0);
            remove_now(n);
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// Removes one output if we still own it (idempotent).
pub fn remove(name: &OutputName) {
    let owned = {
        let mut list = CREATED.lock().unwrap_or_else(|e| e.into_inner());
        let before = list.len();
        list.retain(|n| n != name);
        list.len() != before
    };
    journal();
    if owned {
        remove_now(name);
    }
}

/// Undoes everything (signal handler, shutdown): physical outputs back on
/// first, so the desktop never ends up with no monitor, then headless
/// outputs removed.
pub fn remove_all() {
    SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
    // Sound and microphone back to what they were, our nodes gone.
    let defaults = std::mem::take(&mut *AUDIO_DEFAULTS.lock().unwrap_or_else(|e| e.into_inner()));
    for (kind, ours, previous) in defaults {
        let current = crate::mic::pactl(&[&format!("get-default-{kind}")]);
        if current.is_ok_and(|c| c == ours) {
            match crate::mic::pactl(&[&format!("set-default-{kind}"), &previous]) {
                Ok(_) => tracing::info!("default {kind} back to {previous}"),
                Err(e) => tracing::warn!("restoring default {kind}: {e:#}"),
            }
        }
    }
    crate::mic::remove_leftovers();
    let off = std::mem::take(&mut *DISABLED.lock().unwrap_or_else(|e| e.into_inner()));
    if !off.is_empty() {
        // The saved rules died with their owner; re-applying the user's
        // config brings every configured monitor back as it was.
        let names: Vec<&str> = off.iter().map(|n| n.0.as_str()).collect();
        match HyprlandBackend::connect().and_then(|mut b| b.set_output_enabled(&off[0], true)) {
            Ok(()) => tracing::info!("re-enabled {names:?} (config reload)"),
            Err(e) => tracing::error!("FAILED to re-enable {names:?}: {e:#}"),
        }
    }
    let all = std::mem::take(&mut *CREATED.lock().unwrap_or_else(|e| e.into_inner()));
    for name in &all {
        remove_now(name);
    }
    journal();
}

fn remove_now(name: &OutputName) {
    match HyprlandBackend::connect().and_then(|mut b| b.remove_virtual_output(name)) {
        Ok(()) => tracing::info!("removed {}", name.0),
        Err(e) => tracing::error!("FAILED to remove {}: {e:#}", name.0),
    }
}
