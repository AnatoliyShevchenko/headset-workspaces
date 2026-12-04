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

/// Comparison whose timing doesn't depend on where the strings differ.
pub fn matches(expected: &str, given: &str) -> bool {
    let (a, b) = (expected.as_bytes(), given.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    #[test]
    fn matches() {
        assert!(super::matches("abc123", "abc123"));
        assert!(!super::matches("abc123", "abc124"));
        assert!(!super::matches("abc123", "abc12"));
        assert!(!super::matches("abc123", ""));
    }
}
