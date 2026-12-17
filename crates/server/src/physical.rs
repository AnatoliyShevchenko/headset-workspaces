//! Physical monitors off while a headset is connected (TZ §4.2): their
//! workspaces move to the VR monitor; on disconnect the monitors come back
//! as the user's config describes them (mode, position, scale, rotation)
//! and so do their workspaces. Signal-safe via the cleanup registry.

use anyhow::Result;

use crate::backend::{CompositorBackend, OutputName, WorkspaceId, hyprland::HyprlandBackend};
use crate::cleanup;

pub struct PhysicalOff {
    backend: HyprlandBackend,
    disabled: Vec<OutputName>,
    /// Where each workspace lived before, to move it back.
    workspaces: Vec<(WorkspaceId, OutputName)>,
}

impl PhysicalOff {
    /// Disables every enabled non-virtual output. Blocking (IPC).
    pub fn disable_all() -> Result<Self> {
        let backend = HyprlandBackend::connect()?;
        let targets: Vec<OutputName> = backend
            .outputs()?
            .into_iter()
            .filter(|o| o.enabled && !o.virtual_output)
            .map(|o| o.name)
            .collect();
        // Only what lived on these outputs: the VR monitors' workspaces are
        // the session's business (and those monitors are gone by then).
        let workspaces = backend
            .workspaces()?
            .into_iter()
            .filter(|w| targets.contains(&w.output))
            .map(|w| (w.id, w.output))
            .collect();
        let mut this = Self {
            backend,
            disabled: Vec::new(),
            workspaces,
        };
        for name in targets {
            // Registered first: a signal mid-way still turns it back on.
            cleanup::track_disabled(&name);
            if let Err(e) = this.backend.set_output_enabled(&name, false) {
                cleanup::untrack_disabled(&name);
                return Err(e); // Drop re-enables the ones already off
            }
            tracing::info!("{} off", name.0);
            this.disabled.push(name);
        }
        Ok(this)
    }

    /// A config reload turned physical monitors back on: off again (any
    /// that came on, not only ours). Blocking.
    pub fn reapply(&mut self) -> Result<()> {
        let on: Vec<OutputName> = self
            .backend
            .outputs()?
            .into_iter()
            .filter(|o| o.enabled && !o.virtual_output)
            .map(|o| o.name)
            .collect();
        for name in on {
            if !self.disabled.contains(&name) {
                cleanup::track_disabled(&name);
                self.disabled.push(name.clone());
            }
            self.backend.set_output_enabled(&name, false)?;
            tracing::info!("{} off again (config reload)", name.0);
        }
        Ok(())
    }
}

impl Drop for PhysicalOff {
    fn drop(&mut self) {
        // Back on via the user's own config, not a snapshot: a snapshot taken
        // while VR-1 exists holds positions Hyprland picked around it (e.g.
        // `position = "auto"` pushed DP-1 to x=3000), which would leave a gap
        // once VR-1 is gone. The config also restores mode, scale, rotation.
        if let Some(first) = self.disabled.first() {
            let names: Vec<&str> = self.disabled.iter().map(|n| n.0.as_str()).collect();
            let fresh =
                HyprlandBackend::connect().and_then(|mut b| b.set_output_enabled(first, true));
            match fresh {
                Ok(()) => tracing::info!("{names:?} on (config reload)"),
                Err(e) => tracing::error!("FAILED to re-enable {names:?}: {e:#}"),
            }
        }
        for name in self.disabled.drain(..) {
            cleanup::untrack_disabled(&name);
        }
        // Back to where they were; workspaces that no longer exist are skipped.
        let existing: Vec<WorkspaceId> = match self.backend.workspaces() {
            Ok(ws) => ws.into_iter().map(|w| w.id).collect(),
            Err(e) => return tracing::error!("workspaces: {e:#}"),
        };
        for (ws, output) in &self.workspaces {
            if existing.contains(ws)
                && let Err(e) = self.backend.move_workspace(*ws, output)
            {
                tracing::debug!("move workspace {} back to {}: {e:#}", ws.0, output.0);
            }
        }
    }
}
