//! Client config: `key=value` lines in
//! `/sdcard/Android/data/dev.headsetworkspaces.quest/files/config`
//! (`adb push`). Read once at start.
//!
//! ```text
//! server.desktop=192.168.1.134, 100.94.59.39   # a server: HOST[:PORT] routes tried in order
//! token.desktop=…                               # (e.g. LAN, then Tailscale); its pairing token
//! server.laptop=100.73.229.1                    # more servers: pick one on the control panel
//! token.laptop=…
//! server=…  token=…           # a single unnamed server (older configs)
//!                             # without any server a test pattern is shown
//! filter=ss-quality           # none | ss | ss-quality | sharp | sharp-quality | auto, comma-separated
//! width=1.6                   # monitor width, metres
//! distance=1.5                # distance from the user, metres
//! curve=2                     # monitor curvature radius, metres (0 = flat)
//! gap=3                       # gap between monitors, degrees
//! passthrough=on              # on: mixed reality (the room around the monitor), off: black void
//! economy=auto                # on | off | auto: low bitrate and fps for slow links;
//!                             # auto = on unless the server address is on the LAN
//! economy_kbps=4000           # economy bitrate ceiling per monitor, kbit/s
//! economy_fps=30              # economy refresh ceiling
//! ```
//!
//! Servers paired on the panel (PIN) are kept in `paired`, their
//! certificates in `pins`.
//!
//! Choices made on the control panel (server, route, economy, mixed
//! reality, monitor size, curve and distance) are kept in `panel` next to it and win over the config.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::Path;

use anyhow::{Context, Result, bail};
use log::warn;
use openxr::sys::CompositionLayerSettingsFlagsFB as Flags;

/// Name of the server given as plain `server=`.
const UNNAMED: &str = "server";

#[derive(Debug, Clone)]
pub struct Server {
    pub name: String,
    /// Routes to it, tried in order until one answers (e.g. LAN first, then
    /// Tailscale).
    pub addresses: Vec<String>,
    pub token: String,
    /// Added by pairing on the panel (kept in `paired`), not in `config`.
    pub paired: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EconomyMode {
    On,
    Off,
    /// On unless the server is on a private LAN (Tailscale's 100.64/10
    /// counts as remote: it may well be relayed).
    Auto,
}

impl EconomyMode {
    fn parse(v: &str) -> Result<Self> {
        Ok(match v {
            "on" | "true" | "1" => Self::On,
            "off" | "false" | "0" => Self::Off,
            "auto" => Self::Auto,
            _ => bail!("economy= on|off|auto"),
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Auto => "auto",
        }
    }
}

/// Low bitrate / fps for links that can't carry the full stream (mobile
/// data, Tailscale relays).
#[derive(Debug, Clone, Copy)]
pub struct Economy {
    pub mode: EconomyMode,
    pub kbps: u32,
    pub fps: u32,
}

impl Economy {
    /// Whether to ask the server at `ip` for the economy stream.
    pub fn applies_to(&self, ip: IpAddr) -> bool {
        match self.mode {
            EconomyMode::On => true,
            EconomyMode::Off => false,
            EconomyMode::Auto => route_kind(ip) != RouteKind::Lan,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    Lan,
    Tailscale,
    Internet,
}

pub fn route_kind(ip: IpAddr) -> RouteKind {
    match ip {
        IpAddr::V4(v4) if v4.is_private() || v4.is_loopback() || v4.is_link_local() => {
            RouteKind::Lan
        }
        // 100.64.0.0/10 (CGNAT range, used by Tailscale)
        IpAddr::V4(v4) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64 => {
            RouteKind::Tailscale
        }
        // fd7a:115c:a1e0::/48 (Tailscale)
        IpAddr::V6(v6) if v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0] => RouteKind::Tailscale,
        // fc00::/7 (unique local), fe80::/10, ::1
        IpAddr::V6(v6)
            if v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80 =>
        {
            RouteKind::Lan
        }
        _ => RouteKind::Internet,
    }
}

/// What the control panel last chose; persisted in `panel`.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// Index into `Config::servers`.
    pub server: usize,
    /// Index into that server's addresses; `None` = try them in order.
    pub route: Option<usize>,
    pub economy: EconomyMode,
    pub passthrough: bool,
    /// Width of a 1080p monitor, metres (the panel's size buttons).
    pub width: f32,
    /// Curvature radius, metres; 0 = flat.
    pub curve: f32,
    /// Distance to the monitors, metres.
    pub distance: f32,
    /// The control panel is open (else just its tab).
    pub panel_open: bool,
    /// Desktop sound in the headset.
    pub sound: bool,
    /// The desk window's zone (STAGE space), if marked.
    pub desk: Option<crate::passthrough::Zone>,
}

pub struct Config {
    pub servers: Vec<Server>,
    pub economy: Economy,
    /// Initial choice: from `panel` if present, else the config's defaults.
    pub choice: Choice,
    /// `XR_FB_composition_layer_settings` for the monitor quads: how the
    /// compositor filters them when scaling to the display.
    pub filter: Flags,
    /// Monitor quad width and distance, metres.
    pub width: f32,
    pub distance: f32,
    /// Gap between neighbouring monitors, degrees.
    pub gap_deg: f32,
}

/// Smooths the pixel grid of a 1080p panel at ~1.5 m (user feedback, M2).
const DEFAULT_FILTER: &str = "ss-quality";

fn read_lines(path: &Path) -> Result<Vec<(String, String)>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    Ok(text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let kv = l
                .split_once('=')
                .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()));
            if kv.is_none() {
                warn!("config: ignoring line {l:?}");
            }
            kv
        })
        .collect())
}

fn on_off(key: &str, v: &str) -> Result<bool> {
    match v {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => bail!("{key}= on|off"),
    }
}

impl Config {
    pub fn load(dir: &Path) -> Result<Self> {
        let mut filter = DEFAULT_FILTER.to_owned();
        // ≈ 27" monitor at arm's length.
        let (mut width, mut distance) = (1.6f32, 1.5f32);
        let mut passthrough = true;
        // Curved like a desk monitor, a bit more than 1800R scaled up.
        let mut curve = 2.0f32;
        let mut gap_deg = 3.0f32;
        let mut economy = Economy {
            mode: EconomyMode::Auto,
            kbps: 4000,
            fps: 30,
        };
        // name → addresses / token, in config order
        let mut order: Vec<String> = Vec::new();
        let mut addresses: BTreeMap<String, String> = BTreeMap::new();
        let mut tokens: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in read_lines(&dir.join("config"))? {
            let (key, name) = match k.split_once('.') {
                Some((key, name)) => (key, name.to_owned()),
                None => (k.as_str(), UNNAMED.to_owned()),
            };
            match key {
                "server" => {
                    if !order.contains(&name) {
                        order.push(name.clone());
                    }
                    addresses.insert(name, v);
                }
                "token" => {
                    tokens.insert(name, v);
                }
                "filter" => filter = v,
                "width" => width = v.parse().context("width= metres")?,
                "distance" => distance = v.parse().context("distance= metres")?,
                "curve" => curve = v.parse().context("curve= metres (0 = flat)")?,
                "gap" => gap_deg = v.parse().context("gap= degrees")?,
                "passthrough" => passthrough = on_off("passthrough", &v)?,
                "economy" => economy.mode = EconomyMode::parse(&v)?,
                "economy_kbps" => economy.kbps = v.parse().context("economy_kbps= kbit/s")?,
                "economy_fps" => economy.fps = v.parse().context("economy_fps= Hz")?,
                _ => warn!("config: ignoring {k}"),
            }
        }
        let mut servers = Vec::new();
        for name in order {
            let list: Vec<String> = addresses[&name]
                .split(',')
                .map(|a| a.trim().to_owned())
                .filter(|a| !a.is_empty())
                .collect();
            if list.is_empty() {
                bail!("server {name} has no address");
            }
            // A named server may share the plain `token=`.
            let token = tokens
                .get(&name)
                .or_else(|| tokens.get(UNNAMED))
                .with_context(|| format!("no token for server {name} (token.{name}= or token=)"))?
                .clone();
            servers.push(Server {
                name,
                addresses: list,
                token,
                paired: false,
            });
        }
        // Servers paired on the panel (same syntax as the config); they
        // replace a config entry of the same name.
        let paired = read_lines(&dir.join("paired")).unwrap_or_default();
        let get = |key: &str| {
            paired
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
        };
        for (k, v) in &paired {
            let Some(name) = k.strip_prefix("server.") else {
                continue;
            };
            let Some(token) = get(&format!("token.{name}")) else {
                continue;
            };
            let addresses: Vec<String> = v
                .split(',')
                .map(|a| a.trim().to_owned())
                .filter(|a| !a.is_empty())
                .collect();
            let s = Server {
                name: name.to_owned(),
                addresses,
                token,
                paired: true,
            };
            match servers.iter_mut().find(|x| x.name == name) {
                Some(x) => *x = s,
                None => servers.push(s),
            }
        }

        let mut choice = Choice {
            server: 0,
            route: None,
            economy: economy.mode,
            passthrough,
            width,
            curve,
            distance,
            panel_open: true,
            sound: true,
            desk: None,
        };
        // The panel's last choice, as long as it still fits the config.
        for (k, v) in read_lines(&dir.join("panel")).unwrap_or_default() {
            match k.as_str() {
                "server" => {
                    if let Some(i) = servers.iter().position(|s| s.name == v) {
                        choice.server = i;
                    }
                }
                "route" => choice.route = v.parse().ok(),
                "economy" => choice.economy = EconomyMode::parse(&v).unwrap_or(choice.economy),
                "passthrough" => choice.passthrough = on_off(&k, &v).unwrap_or(choice.passthrough),
                "width" => choice.width = v.parse().unwrap_or(choice.width),
                "curve" => choice.curve = v.parse().unwrap_or(choice.curve),
                "distance" => choice.distance = v.parse().unwrap_or(choice.distance),
                "panel_open" => choice.panel_open = on_off(&k, &v).unwrap_or(choice.panel_open),
                "sound" => choice.sound = on_off(&k, &v).unwrap_or(choice.sound),
                "desk" => choice.desk = crate::passthrough::Zone::from_config(&v),
                _ => {}
            }
        }
        if choice.route.is_some_and(|r| {
            servers
                .get(choice.server)
                .is_none_or(|s| r >= s.addresses.len())
        }) {
            choice.route = None;
        }

        Ok(Self {
            servers,
            economy,
            choice,
            filter: parse_filter(&filter)?,
            width,
            distance,
            gap_deg,
        })
    }
}

/// Writes the servers paired on the panel to `paired` (the token in it,
/// like the config: private app storage).
pub fn save_paired(dir: &Path, servers: &[Server]) -> Result<()> {
    let mut text = String::from("# servers paired on the panel\n");
    for s in servers.iter().filter(|s| s.paired) {
        text += &format!("server.{}={}\n", s.name, s.addresses.join(", "));
        text += &format!("token.{}={}\n", s.name, s.token);
    }
    let tmp = dir.join("paired.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, dir.join("paired")).context("write paired")
}

/// Server certificate fingerprints pinned on first connect, by server
/// name: `pins` next to the config (`name=ab:cd:…`).
pub type Pins = BTreeMap<String, headset_workspaces_transport::Fingerprint>;

pub fn load_pins(dir: &Path) -> Pins {
    read_lines(&dir.join("pins"))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| Some((k, headset_workspaces_transport::parse_fingerprint(&v)?)))
        .collect()
}

pub fn save_pins(dir: &Path, pins: &Pins) -> Result<()> {
    let mut text = String::from("# server certificates trusted on first connect\n");
    for (name, fp) in pins {
        text += &format!(
            "{name}={}\n",
            headset_workspaces_transport::fingerprint_hex(fp)
        );
    }
    let tmp = dir.join("pins.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, dir.join("pins")).context("write pins")
}

/// Saves the panel's choice next to the config.
pub fn save_choice(dir: &Path, servers: &[Server], c: &Choice) -> Result<()> {
    let mut text = String::from("# written by the control panel\n");
    if let Some(s) = servers.get(c.server) {
        text += &format!("server={}\n", s.name);
    }
    if let Some(r) = c.route {
        text += &format!("route={r}\n");
    }
    text += &format!("economy={}\n", c.economy.as_str());
    text += &format!("passthrough={}\n", if c.passthrough { "on" } else { "off" });
    text += &format!("width={:.2}\n", c.width);
    text += &format!("curve={:.2}\n", c.curve);
    text += &format!("distance={:.2}\n", c.distance);
    text += &format!("panel_open={}\n", if c.panel_open { "on" } else { "off" });
    text += &format!("sound={}\n", if c.sound { "on" } else { "off" });
    if let Some(z) = c.desk {
        text += &format!("desk={}\n", z.to_config());
    }
    let path = dir.join("panel");
    let tmp = dir.join("panel.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))
}

fn parse_filter(s: &str) -> Result<Flags> {
    let mut flags = Flags::EMPTY;
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        flags |= match part {
            "none" => Flags::EMPTY,
            "ss" => Flags::NORMAL_SUPER_SAMPLING,
            "ss-quality" => Flags::QUALITY_SUPER_SAMPLING,
            "sharp" => Flags::NORMAL_SHARPENING,
            "sharp-quality" => Flags::QUALITY_SHARPENING,
            "auto" => Flags::AUTO_LAYER_FILTER,
            other => {
                bail!("unknown filter {other:?} (none, ss, ss-quality, sharp, sharp-quality, auto)")
            }
        };
    }
    Ok(flags)
}
