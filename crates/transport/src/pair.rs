//! Finding servers on the LAN and pairing with one by PIN (client side;
//! shared by the headset and the desktop client).

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use headset_workspaces_protocol::{
    Control, DISCOVERY_PORT, Discovery, PROTOCOL_VERSION, decode, encode,
};

use crate::{Fingerprint, Pin};

/// A server that answered a discovery probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    /// Where it answered from, with its QUIC port.
    pub addr: SocketAddr,
    pub fingerprint: Fingerprint,
    /// Speaks our protocol version (otherwise pairing would fail anyway).
    pub compatible: bool,
}

/// Broadcasts a probe on the LAN and collects answers for `wait`.
/// Blocking.
pub fn discover(wait: Duration) -> Result<Vec<Found>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).context("bind UDP")?;
    socket.set_broadcast(true)?;
    let mut nonce = [0u8; 8];
    getrandom(&mut nonce);
    let nonce = u64::from_le_bytes(nonce);
    let probe = encode(&Discovery::Probe { nonce })?;
    socket
        .send_to(&probe, (Ipv4Addr::BROADCAST, DISCOVERY_PORT))
        .context("broadcast the probe")?;
    let deadline = Instant::now() + wait;
    let mut found: Vec<Found> = Vec::new();
    let mut buf = [0u8; 512];
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        socket.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let Ok((n, from)) = socket.recv_from(&mut buf) else {
            break; // timed out
        };
        let Ok(Discovery::Announce {
            nonce: n2,
            protocol_version,
            name,
            port,
            fingerprint,
        }) = decode::<Discovery>(&buf[..n])
        else {
            continue;
        };
        if n2 != nonce {
            continue;
        }
        let f = Found {
            name,
            addr: SocketAddr::new(from.ip(), port),
            fingerprint,
            compatible: protocol_version == PROTOCOL_VERSION,
        };
        if !found.contains(&f) {
            found.push(f);
        }
    }
    Ok(found)
}

fn getrandom(buf: &mut [u8]) {
    // Not secret (matches answers to a probe): time-based is enough.
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    for (i, b) in buf.iter_mut().enumerate() {
        *b = (t >> (i * 8)) as u8 ^ (std::process::id() >> (i % 4 * 8)) as u8;
    }
}

/// What pairing gave us.
#[derive(Debug, Clone)]
pub struct Paired {
    pub name: String,
    pub token: String,
    /// The server's addresses (LAN, Tailscale…).
    pub addresses: Vec<String>,
    /// Its certificate, to pin.
    pub fingerprint: Fingerprint,
}

/// Where pairing stands, for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairStep {
    Connecting,
    /// The PIN is on the desktop; `attempts` left; `code` to compare.
    EnterPin {
        attempts: u8,
        code: String,
    },
}

/// Pairs with the server at `addr`. `expected`: the fingerprint it
/// announced (the connection must show the same certificate). `pins`
/// supplies what the user types; `step` reports progress.
pub async fn pair(
    addr: SocketAddr,
    expected: Option<Fingerprint>,
    device: &str,
    pins: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    mut step: impl FnMut(PairStep),
) -> Result<Paired> {
    step(PairStep::Connecting);
    let pin = Pin {
        expected,
        ..Default::default()
    };
    let session = crate::connect(addr, &pin).await?;
    let fingerprint = pin.seen().context("no server certificate seen")?;
    let code = crate::fingerprint_code(&fingerprint);
    let (_media, mut tx, mut rx) = session.split();
    tx.send(&Control::Pair {
        protocol_version: PROTOCOL_VERSION,
        device: device.to_owned(),
    })
    .await?;
    loop {
        match rx.recv().await? {
            Some(Control::PairChallenge { attempts } | Control::PairRetry { attempts }) => {
                step(PairStep::EnterPin {
                    attempts,
                    code: code.clone(),
                });
                let pin = pins.recv().await.context("pairing cancelled")?;
                tx.send(&Control::PairPin { pin }).await?;
            }
            Some(Control::Paired {
                name,
                token,
                addresses,
            }) => {
                tx.close("paired");
                return Ok(Paired {
                    name,
                    token,
                    addresses,
                    fingerprint,
                });
            }
            Some(Control::Reject { reason }) => bail!("server refused: {reason}"),
            other => bail!("unexpected reply while pairing: {other:?}"),
        }
    }
}
