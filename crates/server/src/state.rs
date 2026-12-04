//! What the server remembers between sessions (TZ §4.2, §4.2.1): the VR
//! monitors with their modes, and which workspace lived on which of them.
//! Put the headset on again and everything is back where it was.
//!
//! `$XDG_CONFIG_HOME/headset-workspaces/state.json`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// VR monitors by slot (VR-1 = 0), in slot order.
    pub monitors: Vec<SavedMonitor>,
    /// Workspace id → slot it was on when the last session ended.
    pub workspaces: BTreeMap<i64, u8>,
    /// Slots left to right as the user arranged them (empty: the default,
    /// VR-1 in the middle).
    #[serde(default)]
    pub order: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedMonitor {
    pub slot: u8,
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub scale: f64,
}

fn path() -> Result<PathBuf> {
    Ok(crate::pairing::config_dir()?.join("state.json"))
}

impl State {
    /// Missing or unreadable state is not an error: start fresh.
    pub fn load() -> Self {
        let Ok(path) = path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("ignoring {}: {e}", path.display());
                Self::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                tracing::warn!("can't read {}: {e}", path.display());
                Self::default()
            }
        }
    }

    /// Written to a temp file and renamed, so a crash never leaves half a file.
    pub fn save(&self) -> Result<()> {
        let path = path()?;
        std::fs::create_dir_all(path.parent().context("no parent dir")?)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let s = State {
            monitors: vec![SavedMonitor {
                slot: 0,
                width: 2560,
                height: 1440,
                refresh_mhz: 60_000,
                scale: 4.0 / 3.0,
            }],
            workspaces: BTreeMap::from([(3, 1), (7, 2)]),
            order: vec![2, 0, 1],
        };
        let back: State = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.monitors, s.monitors);
        assert_eq!(back.workspaces, s.workspaces);
        assert_eq!(back.order, s.order);
        // state written before the order existed still loads
        let old: State = serde_json::from_str(r#"{"monitors":[],"workspaces":{}}"#).unwrap();
        assert!(old.order.is_empty());
    }
}
