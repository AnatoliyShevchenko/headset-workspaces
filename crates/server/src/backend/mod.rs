//! Compositor abstraction (TZ §4.0).
//!
//! Only virtual outputs, workspaces and output enable/disable depend on the
//! compositor. Capture, encoding, audio, lid handling and transport do not.

pub mod hyprland;

use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCaps {
    pub virtual_outputs: bool,
    pub workspace_move: bool,
    pub cursor_position: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// Millihertz (60 Hz = 60_000).
    pub refresh_mhz: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

/// Compositor's own output name (`eDP-1`, `HEADLESS-2`, …).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OutputName(pub String);

#[derive(Debug, Clone, PartialEq)]
pub struct OutputInfo {
    pub name: OutputName,
    pub description: String,
    pub mode: Mode,
    pub position: Position,
    pub scale: f64,
    /// wl_output transform (0–7); odd values rotate by 90°/270°.
    pub transform: u32,
    pub enabled: bool,
    pub virtual_output: bool,
}

impl OutputInfo {
    /// Size in global layout coordinates (after rotation and scale).
    pub fn logical_size(&self) -> (i32, i32) {
        let (w, h) = if self.transform % 2 == 1 {
            (self.mode.height, self.mode.width)
        } else {
            (self.mode.width, self.mode.height)
        };
        (
            (w as f64 / self.scale).round() as i32,
            (h as f64 / self.scale).round() as i32,
        )
    }
}

/// Compositor workspace id (Hyprland: numeric, may be negative for special ones).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WorkspaceId(pub i64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub id: WorkspaceId,
    pub name: String,
    pub output: OutputName,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorPos {
    /// Global layout coordinates.
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompositorEvent {
    OutputAdded(OutputName),
    OutputRemoved(OutputName),
    WorkspaceChanged {
        workspace: WorkspaceId,
        output: OutputName,
    },
    /// The compositor re-read its config: it re-applies the user's monitor
    /// rules, so physical outputs come back and virtual ones lose their mode.
    ConfigReloaded,
}

pub trait CompositorBackend {
    fn capabilities(&self) -> BackendCaps;

    fn outputs(&self) -> Result<Vec<OutputInfo>>;
    fn set_output_enabled(&mut self, name: &OutputName, enabled: bool) -> Result<()>;

    /// `scale`: compositor scale factor (e.g. 1.33 for a 1440p stream that
    /// lays out like 1080p, just sharper).
    fn create_virtual_output(
        &mut self,
        mode: Mode,
        pos: Position,
        scale: f64,
    ) -> Result<OutputName>;
    fn remove_virtual_output(&mut self, name: &OutputName) -> Result<()>;
    fn configure_output(
        &mut self,
        name: &OutputName,
        mode: Mode,
        pos: Position,
        scale: f64,
    ) -> Result<()>;

    fn workspaces(&self) -> Result<Vec<WorkspaceInfo>>;
    fn move_workspace(&mut self, ws: WorkspaceId, output: &OutputName) -> Result<()>;

    /// Used when the capture protocol can't provide the cursor position.
    fn cursor_position(&self) -> Result<Option<CursorPos>>;

    /// Blocking event source; the server runs it on its own thread.
    fn events(&mut self) -> Result<Box<dyn Iterator<Item = Result<CompositorEvent>> + Send>>;
}
