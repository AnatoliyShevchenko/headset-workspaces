//! Registry of headless outputs this process created, so they are removed
//! on every exit path: normal return, error, Ctrl-C/SIGTERM (TZ §4.2 "no
//! blind mode" starts here: never leave stray monitors behind).

use std::sync::Mutex;

use crate::backend::{CompositorBackend, OutputName, hyprland::HyprlandBackend};

static CREATED: Mutex<Vec<OutputName>> = Mutex::new(Vec::new());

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

/// Removes everything we created (signal handler, shutdown).
pub fn remove_all() {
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
