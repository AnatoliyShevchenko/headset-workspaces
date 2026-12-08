//! Pairing token: a client must present it in `Hello` before the server
//! creates a monitor. Stored in `$XDG_CONFIG_HOME/headset-workspaces/token`
//! (mode 0600), generated on first use.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

/// `$XDG_CONFIG_HOME/headset-workspaces` (token, saved state).
pub fn config_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(base.join("headset-workspaces"))
}

pub fn token_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("token"))
}

/// Loads the token (creating it on first run) and returns it with its path.
pub fn load_or_create() -> Result<(String, PathBuf)> {
    let path = token_path()?;
    match std::fs::read_to_string(&path) {
        Ok(t) if !t.trim().is_empty() => return Ok((t.trim().to_owned(), path)),
        Ok(_) => bail!(
            "{} is empty; delete it to generate a new token",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    }

    let mut bytes = [0u8; 16];
    rustix::rand::getrandom(&mut bytes, rustix::rand::GetRandomFlags::empty())?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("create {}", path.display()))?;
    writeln!(f, "{token}")?;
    tracing::info!("generated pairing token in {}", path.display());
    Ok((token, path))
}

/// The server's TLS identity, generated on first use and kept (clients pin
/// its fingerprint): `server-cert.der` / `server-key.der` (mode 0600).
pub fn identity() -> Result<headset_workspaces_transport::Identity> {
    let dir = config_dir()?;
    let (cert, key) = (dir.join("server-cert.der"), dir.join("server-key.der"));
    if let (Ok(cert_der), Ok(key_der)) = (std::fs::read(&cert), std::fs::read(&key)) {
        return Ok(headset_workspaces_transport::Identity { cert_der, key_der });
    }
    let id = headset_workspaces_transport::Identity::generate()?;
    std::fs::create_dir_all(&dir)?;
    for (path, data) in [(&key, &id.key_der), (&cert, &id.cert_der)] {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        f.write_all(data)?;
    }
    tracing::info!("generated the server certificate in {}", dir.display());
    Ok(id)
}

/// Devices paired by PIN, each with its own token
/// (`devices.json`, mode 0600). Remove an entry to revoke a device.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Devices {
    pub devices: Vec<Device>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Device {
    pub name: String,
    pub token: String,
    /// Unix seconds.
    pub paired_at: u64,
}

fn devices_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("devices.json"))
}

impl Devices {
    /// Missing file: no devices.
    pub fn load() -> Self {
        devices_path()
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = devices_path()?;
        let tmp = path.with_extension("json.tmp");
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(&serde_json::to_vec_pretty(self)?)?;
        drop(f);
        std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))
    }

    /// Adds a device with a fresh token; returns the token.
    pub fn add(&mut self, name: &str) -> Result<String> {
        let token = random_hex(16)?;
        let paired_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.devices.push(Device {
            name: name.to_owned(),
            token: token.clone(),
            paired_at,
        });
        Ok(token)
    }
}

/// Whether `given` is the server token or a paired device's token. Reads
/// the devices file every time: a revoked device is out at once.
pub fn token_accepted(server_token: &str, given: &str) -> bool {
    // Every comparison is made (no early exit on a match).
    let devices = Devices::load();
    let mut ok = matches(server_token, given);
    for d in &devices.devices {
        ok |= matches(&d.token, given);
    }
    ok
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut b = vec![0u8; bytes];
    rustix::rand::getrandom(&mut b, rustix::rand::GetRandomFlags::empty())?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// A six-digit PIN, uniform.
pub fn random_pin() -> Result<String> {
    loop {
        let mut b = [0u8; 4];
        rustix::rand::getrandom(&mut b, rustix::rand::GetRandomFlags::empty())?;
        let n = u32::from_le_bytes(b);
        // reject the top sliver so every PIN is equally likely
        if n < u32::MAX - u32::MAX % 1_000_000 {
            return Ok(format!("{:06}", n % 1_000_000));
        }
    }
}

/// This host's name, e.g. `desktop` (what the headset lists).
pub fn host_name() -> String {
    let n = rustix::system::uname();
    let name = n.nodename().to_string_lossy().into_owned();
    if name.is_empty() {
        "server".into()
    } else {
        name
    }
}

/// This host's IPv4 addresses a headset may reach: LAN and Tailscale,
/// not loopback / container bridges.
pub fn host_addresses() -> Vec<String> {
    let Ok(out) = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            // "2: wlan0    inet 192.168.1.134/24 brd … scope global …"
            let mut f = l.split_whitespace();
            let ifname = f.nth(1)?;
            let addr = f.skip_while(|w| *w != "inet").nth(1)?;
            let skip = ["lo", "docker", "br-", "veth", "virbr", "podman", "lxc"];
            (!skip.iter().any(|p| ifname.starts_with(p)))
                .then(|| addr.split('/').next().unwrap_or(addr).to_owned())
        })
        .collect()
}

/// Comparison whose timing doesn't depend on where the strings differ.
pub fn matches(expected: &str, given: &str) -> bool {
    let (a, b) = (expected.as_bytes(), given.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    #[test]
    fn pin_is_six_digits() {
        for _ in 0..100 {
            let p = super::random_pin().unwrap();
            assert_eq!(p.len(), 6);
            assert!(p.chars().all(|c| c.is_ascii_digit()));
        }
    }

    #[test]
    fn matches() {
        assert!(super::matches("abc123", "abc123"));
        assert!(!super::matches("abc123", "abc124"));
        assert!(!super::matches("abc123", "abc12"));
        assert!(!super::matches("abc123", ""));
    }
}
