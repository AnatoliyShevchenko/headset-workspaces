//! Answering headsets that look for servers on the LAN: a `Probe`
//! broadcast to UDP `DISCOVERY_PORT` gets an `Announce` (name, QUIC port,
//! certificate fingerprint) back. Plain UDP: nothing secret is said, and
//! the fingerprint is what the headset then holds the QUIC connection to.

use std::net::UdpSocket;

use anyhow::{Context, Result};
use headset_workspaces_protocol::{DISCOVERY_PORT, Discovery, PROTOCOL_VERSION, decode, encode};

/// Starts the responder thread (runs for the life of the process).
pub fn start(quic_port: u16, fingerprint: [u8; 32]) -> Result<()> {
    let socket = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT))
        .with_context(|| format!("bind UDP {DISCOVERY_PORT}"))?;
    let name = crate::pairing::host_name();
    tracing::info!("answering discovery on UDP {DISCOVERY_PORT} as «{name}»");
    std::thread::Builder::new()
        .name("discovery".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                let Ok((n, from)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                let Ok(Discovery::Probe { nonce }) = decode::<Discovery>(&buf[..n]) else {
                    continue; // not ours
                };
                let reply = Discovery::Announce {
                    nonce,
                    protocol_version: PROTOCOL_VERSION,
                    name: name.clone(),
                    port: quic_port,
                    fingerprint,
                };
                if let Ok(bytes) = encode(&reply) {
                    let _ = socket.send_to(&bytes, from);
                }
                tracing::debug!("discovery: answered {from}");
            }
        })?;
    Ok(())
}
