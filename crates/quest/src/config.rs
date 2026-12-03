//! Client config: `key=value` lines in
//! `/sdcard/Android/data/dev.headsetworkspaces.quest/files/config`
//! (`adb push`). Read once at start.
//!
//! ```text
//! server=192.168.1.134, 100.94.59.39   # HOST[:PORT], tried in order (e.g. LAN, then Tailscale);
//!                                       # without it a test pattern is shown
//! token=…                     # `headset-workspaces-server token`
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

use std::path::Path;

use anyhow::{Context, Result, bail};
use log::warn;
use openxr::sys::CompositionLayerSettingsFlagsFB as Flags;

pub struct Server {
    /// Tried in order until one answers (e.g. LAN first, then Tailscale).
    pub addresses: Vec<String>,
    pub token: String,
    pub economy: Economy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EconomyMode {
    On,
    Off,
    /// On unless the server is on a private LAN (Tailscale's 100.64/10
    /// counts as remote: it may well be relayed).
    Auto,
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
    pub fn applies_to(&self, ip: std::net::IpAddr) -> bool {
        use std::net::IpAddr;
        match self.mode {
            EconomyMode::On => true,
            EconomyMode::Off => false,
            EconomyMode::Auto => !match ip {
                IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
                // fc00::/7 (unique local), fe80::/10
                IpAddr::V6(v6) => {
                    v6.is_loopback()
                        || (v6.segments()[0] & 0xfe00) == 0xfc00
                        || (v6.segments()[0] & 0xffc0) == 0xfe80
                }
            },
        }
    }
}

pub struct Config {
    pub server: Option<Server>,
    /// `XR_FB_composition_layer_settings` for the monitor quads: how the
    /// compositor filters them when scaling to the display.
    pub filter: Flags,
    /// Monitor quad width and distance, metres.
    pub width: f32,
    pub distance: f32,
    /// Curvature radius of the monitors, metres; 0 = flat.
    pub curve: f32,
    /// Gap between neighbouring monitors, degrees.
    pub gap_deg: f32,
    /// Start in mixed reality (toggle in the headset with grip + stick).
    pub passthrough: bool,
}

/// Smooths the pixel grid of a 1080p panel at ~1.5 m (user feedback, M2).
const DEFAULT_FILTER: &str = "ss-quality";

impl Config {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("config");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let (mut address, mut token, mut filter) = (None, None, DEFAULT_FILTER.to_owned());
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
        for line in text
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim())
            .filter(|l| !l.is_empty())
        {
            match line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
                Some(("server", v)) => address = Some(v.to_owned()),
                Some(("token", v)) => token = Some(v.to_owned()),
                Some(("filter", v)) => filter = v.to_owned(),
                Some(("width", v)) => width = v.parse().context("width= metres")?,
                Some(("distance", v)) => distance = v.parse().context("distance= metres")?,
                Some(("curve", v)) => curve = v.parse().context("curve= metres (0 = flat)")?,
                Some(("gap", v)) => gap_deg = v.parse().context("gap= degrees")?,
                Some(("passthrough", v)) => {
                    passthrough = match v {
                        "on" | "true" | "1" => true,
                        "off" | "false" | "0" => false,
                        _ => bail!("passthrough= on|off"),
                    }
                }
                Some(("economy", v)) => {
                    economy.mode = match v {
                        "on" | "true" | "1" => EconomyMode::On,
                        "off" | "false" | "0" => EconomyMode::Off,
                        "auto" => EconomyMode::Auto,
                        _ => bail!("economy= on|off|auto"),
                    }
                }
                Some(("economy_kbps", v)) => {
                    economy.kbps = v.parse().context("economy_kbps= kbit/s")?
                }
                Some(("economy_fps", v)) => economy.fps = v.parse().context("economy_fps= Hz")?,
                _ => warn!("config: ignoring line {line:?}"),
            }
        }
        let server = match (address, token) {
            (Some(address), Some(token)) => Some(Server {
                addresses: address
                    .split(',')
                    .map(|a| a.trim().to_owned())
                    .filter(|a| !a.is_empty())
                    .collect(),
                token,
                economy,
            }),
            (None, None) => None,
            _ => bail!("config needs both server= and token="),
        };
        if server.as_ref().is_some_and(|s| s.addresses.is_empty()) {
            bail!("server= has no address");
        }
        Ok(Self {
            server,
            filter: parse_filter(&filter)?,
            width,
            distance,
            curve,
            gap_deg,
            passthrough,
        })
    }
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
