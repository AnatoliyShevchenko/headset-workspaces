//! Hyprland backend over the IPC sockets (TZ §4.1).
//!
//! `.socket.sock` takes one command per connection and replies until EOF;
//! `.socket2.sock` streams `event>>data` lines.
//!
//! Targets the Lua config (Hyprland 0.57+): `keyword` replies `unknown request`
//! and `dispatch` takes Lua, so every change goes through `eval <lua>`
//! (`hl.monitor{…}`, `hl.dispatch(hl.dsp.…)`). Queries still use `j/…`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::{
    BackendCaps, CompositorBackend, CompositorEvent, CursorPos, Mode, OutputInfo, OutputName,
    Position, WorkspaceId, WorkspaceInfo,
};

const HEADLESS_PREFIX: &str = "HEADLESS-";

pub struct HyprlandBackend {
    dir: PathBuf,
    /// Mode/position/scale of outputs we disabled, restored on re-enable
    /// (so `eDP-1` comes back exactly as the user's config had it).
    disabled: HashMap<String, MonitorRule>,
}

#[derive(Debug, Clone, PartialEq)]
struct MonitorRule {
    mode: Mode,
    pos: Position,
    scale: f64,
    /// wl_output transform (rotation); restoring a rotated screen needs it.
    transform: u32,
}

impl MonitorRule {
    fn to_lua(&self, output: &str) -> String {
        format!(
            "hl.monitor({{ output = {}, mode = {}, position = {}, scale = {}, transform = {} }})",
            lua_str(output),
            lua_str(&mode_str(self.mode)),
            lua_str(&format!("{}x{}", self.pos.x, self.pos.y)),
            lua_str(&self.scale.to_string()),
            self.transform,
        )
    }
}

impl HyprlandBackend {
    /// Finds the instance from `HYPRLAND_INSTANCE_SIGNATURE`; if it's unset
    /// (e.g. a systemd user service), picks the newest instance directory.
    pub fn connect() -> Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        let base = PathBuf::from(runtime).join("hypr");
        let dir = match std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
            Some(sig) => base.join(sig),
            None => newest_instance(&base)?,
        };
        if !dir.join(".socket.sock").exists() {
            bail!("no Hyprland socket in {}", dir.display());
        }
        Ok(Self {
            dir,
            disabled: HashMap::new(),
        })
    }

    /// The newest instance whose IPC actually answers, whatever the
    /// environment says (a crashed Hyprland leaves its socket file behind;
    /// a service may have inherited a stale signature).
    pub fn discover() -> Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        let base = PathBuf::from(runtime).join("hypr");
        let mut found: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&base)
            .with_context(|| format!("read {}", base.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join(".socket.sock").exists())
            .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
            .collect();
        found.sort_by_key(|f| std::cmp::Reverse(f.0)); // newest first
        found
            .into_iter()
            .map(|(_, dir)| Self {
                dir,
                disabled: HashMap::new(),
            })
            .find(|b| b.alive())
            .context("no running Hyprland instance answers")
    }

    /// The IPC socket answers (not just exists).
    pub fn alive(&self) -> bool {
        self.request("j/version").is_ok_and(|r| !r.is_empty())
    }

    /// This instance's Wayland socket name, from its `hyprland.lock`
    /// (second line: `wayland-N`).
    pub fn wayland_display(&self) -> Option<String> {
        let lock = std::fs::read_to_string(self.dir.join("hyprland.lock")).ok()?;
        lock.lines()
            .nth(1)
            .map(str::trim)
            .filter(|s| s.starts_with("wayland-"))
            .map(str::to_owned)
    }

    /// The instance signature (its directory name under `$XDG_RUNTIME_DIR/hypr`).
    pub fn instance_signature(&self) -> Option<&str> {
        self.dir.file_name()?.to_str()
    }

    /// Sends a raw IPC command (`j/monitors`, `eval …`, `output …`).
    pub fn request(&self, cmd: &str) -> Result<String> {
        let path = self.dir.join(".socket.sock");
        let mut sock =
            UnixStream::connect(&path).with_context(|| format!("connect {}", path.display()))?;
        sock.write_all(cmd.as_bytes())?;
        let mut reply = String::new();
        sock.read_to_string(&mut reply)?;
        Ok(reply)
    }

    fn json<T: for<'de> Deserialize<'de>>(&self, cmd: &str) -> Result<T> {
        let reply = self.request(&format!("j/{cmd}"))?;
        serde_json::from_str(&reply).with_context(|| format!("parse reply to `{cmd}`: {reply}"))
    }

    /// For commands that reply `ok` on success.
    fn command(&self, cmd: &str) -> Result<()> {
        let reply = self.request(cmd)?;
        if reply.trim() != "ok" {
            bail!("`{cmd}` failed: {}", reply.trim());
        }
        Ok(())
    }

    /// Hyprland's `eval` IPC request (the only way to change config at runtime
    /// with a Lua config). Callers build the code from fixed templates and
    /// quote every value with [`lua_str`], so no caller input is executed as code.
    fn eval(&self, lua: &str) -> Result<()> {
        self.command(&format!("eval {lua}"))
    }

    fn monitors(&self) -> Result<Vec<HyprMonitor>> {
        self.json("monitors all")
    }
}

/// Quotes a string as a Lua literal.
fn lua_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push_str(&format!("\\{}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn newest_instance(base: &std::path::Path) -> Result<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(base).with_context(|| format!("read {}", base.display()))? {
        let path = entry?.path();
        if !path.join(".socket.sock").exists() {
            continue;
        }
        let mtime = path.metadata()?.modified()?;
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
        .context("no running Hyprland instance found")
}

fn mode_str(mode: Mode) -> String {
    format!(
        "{}x{}@{}",
        mode.width,
        mode.height,
        mode.refresh_mhz as f64 / 1000.0
    )
}

fn workspace_move_lua(ws: WorkspaceId, output: &str) -> String {
    format!(
        "hl.dispatch(hl.dsp.workspace.move({{ workspace = {}, monitor = {} }}))",
        lua_str(&ws.0.to_string()),
        lua_str(output),
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HyprMonitor {
    name: String,
    description: String,
    width: u32,
    height: u32,
    refresh_rate: f64,
    x: i32,
    y: i32,
    scale: f64,
    transform: u32,
    disabled: bool,
}

impl HyprMonitor {
    fn rule(&self) -> MonitorRule {
        MonitorRule {
            mode: Mode {
                width: self.width,
                height: self.height,
                refresh_mhz: (self.refresh_rate * 1000.0).round() as u32,
            },
            pos: Position {
                x: self.x,
                y: self.y,
            },
            scale: self.scale,
            transform: self.transform,
        }
    }
}

#[derive(Debug, Deserialize)]
struct HyprWorkspace {
    id: i64,
    name: String,
    monitor: String,
}

#[derive(Debug, Deserialize)]
struct HyprCursor {
    x: f64,
    y: f64,
}

impl CompositorBackend for HyprlandBackend {
    fn capabilities(&self) -> BackendCaps {
        BackendCaps {
            virtual_outputs: true,
            workspace_move: true,
            cursor_position: true,
        }
    }

    fn outputs(&self) -> Result<Vec<OutputInfo>> {
        Ok(self
            .monitors()?
            .into_iter()
            .map(|m| {
                let rule = m.rule();
                OutputInfo {
                    virtual_output: m.name.starts_with(HEADLESS_PREFIX),
                    mode: rule.mode,
                    position: rule.pos,
                    scale: rule.scale,
                    transform: m.transform,
                    enabled: !m.disabled,
                    description: m.description,
                    name: OutputName(m.name),
                }
            })
            .collect())
    }

    fn set_output_enabled(&mut self, name: &OutputName, enabled: bool) -> Result<()> {
        if enabled {
            // Restore what we saved on disable; if the server restarted in
            // between, re-applying the user's config brings the output back.
            match self.disabled.remove(&name.0) {
                Some(rule) => self.eval(&rule.to_lua(&name.0)),
                None => self.eval("hl.dispatch(hl.dsp.reload_config())"),
            }
        } else {
            let m = self
                .monitors()?
                .into_iter()
                .find(|m| m.name == name.0)
                .with_context(|| format!("no output {}", name.0))?;
            if !m.disabled {
                self.disabled.insert(name.0.clone(), m.rule());
            }
            self.eval(&format!(
                "hl.monitor({{ output = {}, disabled = true }})",
                lua_str(&name.0)
            ))
        }
    }

    fn create_virtual_output(
        &mut self,
        mode: Mode,
        pos: Position,
        scale: f64,
    ) -> Result<OutputName> {
        let before: HashSet<String> = self.monitors()?.into_iter().map(|m| m.name).collect();
        self.command("output create headless")?;
        let name = self
            .monitors()?
            .into_iter()
            .map(|m| m.name)
            .find(|n| !before.contains(n))
            .context("headless output was not created")?;
        let name = OutputName(name);
        self.configure_output(&name, mode, pos, scale)?;
        Ok(name)
    }

    fn remove_virtual_output(&mut self, name: &OutputName) -> Result<()> {
        if !name.0.starts_with(HEADLESS_PREFIX) {
            bail!("refusing to remove non-headless output {}", name.0);
        }
        self.command(&format!("output remove {}", name.0))
    }

    fn configure_output(
        &mut self,
        name: &OutputName,
        mode: Mode,
        pos: Position,
        scale: f64,
    ) -> Result<()> {
        self.eval(
            &MonitorRule {
                mode,
                pos,
                scale,
                transform: 0,
            }
            .to_lua(&name.0),
        )
    }

    fn workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        let list: Vec<HyprWorkspace> = self.json("workspaces")?;
        Ok(list
            .into_iter()
            .map(|w| WorkspaceInfo {
                id: WorkspaceId(w.id),
                name: w.name,
                output: OutputName(w.monitor),
            })
            .collect())
    }

    fn move_workspace(&mut self, ws: WorkspaceId, output: &OutputName) -> Result<()> {
        self.eval(&workspace_move_lua(ws, &output.0))
    }

    fn cursor_position(&self) -> Result<Option<CursorPos>> {
        let c: HyprCursor = self.json("cursorpos")?;
        Ok(Some(CursorPos { x: c.x, y: c.y }))
    }

    fn events(&mut self) -> Result<Box<dyn Iterator<Item = Result<CompositorEvent>> + Send>> {
        let sock =
            UnixStream::connect(self.dir.join(".socket2.sock")).context("connect .socket2.sock")?;
        let lines = BufReader::new(sock).lines();
        Ok(Box::new(lines.filter_map(|line| match line {
            Ok(line) => parse_event(&line).map(Ok),
            Err(e) => Some(Err(e.into())),
        })))
    }
}

fn parse_event(line: &str) -> Option<CompositorEvent> {
    let (event, data) = line.split_once(">>")?;
    match event {
        // `monitoraddedv2>>ID,NAME,DESCRIPTION`
        "monitoraddedv2" => Some(CompositorEvent::OutputAdded(OutputName(
            data.split(',').nth(1)?.into(),
        ))),
        // `monitorremovedv2>>ID,NAME,DESCRIPTION`
        "monitorremovedv2" => Some(CompositorEvent::OutputRemoved(OutputName(
            data.split(',').nth(1)?.into(),
        ))),
        // `moveworkspacev2>>WSID,WSNAME,MONNAME`
        "moveworkspacev2" => {
            let mut it = data.splitn(3, ',');
            let id = it.next()?.parse().ok()?;
            let _name = it.next()?;
            Some(CompositorEvent::WorkspaceChanged {
                workspace: WorkspaceId(id),
                output: OutputName(it.next()?.into()),
            })
        }
        "configreloaded" => Some(CompositorEvent::ConfigReloaded),
        _ => None,
    }
}

/// Compositor events read on their own thread; stops when dropped.
pub struct EventWatch {
    sock: UnixStream,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HyprlandBackend {
    /// Calls `on_event` for each event until it returns false, the
    /// compositor goes away or the watch is dropped.
    pub fn watch_events(
        &self,
        mut on_event: impl FnMut(CompositorEvent) -> bool + Send + 'static,
    ) -> Result<EventWatch> {
        let sock =
            UnixStream::connect(self.dir.join(".socket2.sock")).context("connect .socket2.sock")?;
        let reader = BufReader::new(sock.try_clone()?);
        let thread = std::thread::Builder::new()
            .name("hypr-events".into())
            .spawn(move || {
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if let Some(ev) = parse_event(&line)
                        && !on_event(ev)
                    {
                        break;
                    }
                }
            })?;
        Ok(EventWatch {
            sock,
            thread: Some(thread),
        })
    }
}

impl Drop for EventWatch {
    fn drop(&mut self) {
        // Ends the blocked read on the reader's clone of the socket.
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events() {
        assert_eq!(
            parse_event("monitoraddedv2>>3,HEADLESS-2,Headless output"),
            Some(CompositorEvent::OutputAdded(OutputName(
                "HEADLESS-2".into()
            )))
        );
        assert_eq!(
            parse_event("moveworkspacev2>>4,4,HEADLESS-2"),
            Some(CompositorEvent::WorkspaceChanged {
                workspace: WorkspaceId(4),
                output: OutputName("HEADLESS-2".into())
            })
        );
        assert_eq!(
            parse_event("configreloaded>>"),
            Some(CompositorEvent::ConfigReloaded)
        );
        assert_eq!(parse_event("activewindow>>kitty,~"), None);
    }

    #[test]
    fn builds_lua() {
        let rule = MonitorRule {
            mode: Mode {
                width: 1920,
                height: 1080,
                refresh_mhz: 144_149,
            },
            pos: Position { x: -1920, y: 0 },
            scale: 1.0,
            transform: 1,
        };
        assert_eq!(
            rule.to_lua("eDP-1"),
            r#"hl.monitor({ output = "eDP-1", mode = "1920x1080@144.149", position = "-1920x0", scale = "1", transform = 1 })"#
        );
        assert_eq!(
            workspace_move_lua(WorkspaceId(4), "HEADLESS-2"),
            r#"hl.dispatch(hl.dsp.workspace.move({ workspace = "4", monitor = "HEADLESS-2" }))"#
        );
        assert_eq!(lua_str(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn formats_mode() {
        assert_eq!(
            mode_str(Mode {
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000
            }),
            "1920x1080@60"
        );
    }
}
