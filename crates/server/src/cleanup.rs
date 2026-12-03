//! Registry of what this process changed on the desktop — headless outputs
//! it created and physical outputs it turned off — so every exit path
//! (normal return, error, Ctrl-C/SIGTERM) undoes it (TZ §4.2 "no blind
//! mode": never leave the user without a screen or with stray monitors).

use std::sync::Mutex;

use crate::backend::{CompositorBackend, OutputName, hyprland::HyprlandBackend};

static CREATED: Mutex<Vec<OutputName>> = Mutex::new(Vec::new());
static DISABLED: Mutex<Vec<OutputName>> = Mutex::new(Vec::new());

pub fn track_disabled(name: &OutputName) {
    DISABLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(name.clone());
}

/// The output is back on (restored by its owner).
pub fn untrack_disabled(name: &OutputName) {
    DISABLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|n| n != name);
}

pub fn track(name: &OutputName) {
    CREATED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(name.clone());
}

/// Removes one output if we still own it (idempotent).
pub fn remove(name: &OutputName) {
    let owned = {
        let mut list = CREATED.lock().unwrap_or_else(|e| e.into_inner());
        let before = list.len();
        list.retain(|n| n != name);
        list.len() != before
    };
    if owned {
        remove_now(name);
    }
}

/// Undoes everything (signal handler, shutdown): physical outputs back on
/// first, so the desktop never ends up with no monitor, then headless
/// outputs removed.
pub fn remove_all() {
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
}

fn remove_now(name: &OutputName) {
    match HyprlandBackend::connect().and_then(|mut b| b.remove_virtual_output(name)) {
        Ok(()) => tracing::info!("removed {}", name.0),
        Err(e) => tracing::error!("FAILED to remove {}: {e:#}", name.0),
    }
}
