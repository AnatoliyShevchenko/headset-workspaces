//! Debug desktop client (TZ §9, M1).
//!
//! `headset-workspaces-desktop HOST[:PORT] | mpv --profile=low-latency --untimed --demuxer-lavf-format=hevc -`
//!
//! Connects, reassembles frames, asks for an IDR after loss and writes the
//! HEVC stream (Annex B + AUD per frame) to stdout. Stats go to stderr.

use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use headset_workspaces_protocol::video::{HEVC_AUD, Reassembled, Reassembler};
use headset_workspaces_protocol::{
    Capabilities, Codec, Control, DEFAULT_PORT, Media, PROTOCOL_VERSION,
};
use tracing_subscriber::EnvFilter;

/// Don't ask for IDRs more often than this; one IDR fixes everything.
const RECOVERY_THROTTLE: Duration = Duration::from_millis(250);

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    const USAGE: &str = "usage: headset-workspaces-desktop HOST[:PORT] [--token TOKEN] | mpv --profile=low-latency --untimed --demuxer-lavf-format=hevc -\n\
        (token: `headset-workspaces-server token` on the server, or env HW_TOKEN)";
    let mut args = std::env::args().skip(1);
    let (mut target, mut token) = (None, std::env::var("HW_TOKEN").ok());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--token" => token = Some(args.next().context(USAGE)?),
            _ if target.is_none() => target = Some(a),
            _ => bail!("{USAGE}"),
        }
    }
    let addr = resolve(&target.context(USAGE)?)?;
    let token = token.context("no pairing token (--token or HW_TOKEN)")?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run(addr, token))
}

/// `1.2.3.4`, `1.2.3.4:5`, `::1`, `[::1]:5`, `host`, `host:5`.
fn resolve(target: &str) -> Result<SocketAddr> {
    if let Ok(addr) = target.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = target.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    }
    let with_port = if target.contains(':') {
        target.to_owned()
    } else {
        format!("{target}:{DEFAULT_PORT}")
    };
    with_port
        .to_socket_addrs()?
        .next()
        .with_context(|| format!("can't resolve {target}"))
}

fn now_us(start: Instant) -> u64 {
    start.elapsed().as_micros() as u64
}

async fn run(addr: SocketAddr, token: String) -> Result<()> {
    let start = Instant::now();
    let session = headset_workspaces_transport::connect(addr).await?;
    let (media, mut ctl_tx, mut ctl_rx) = session.split();

    ctl_tx
        .send(&Control::Hello {
            protocol_version: PROTOCOL_VERSION,
            token,
            capabilities: Capabilities {
                decoders: vec![Codec::Hevc],
                max_monitors: 1,
                audio: false,
                mic: false,
            },
        })
        .await?;
    match ctl_rx.recv().await? {
        Some(Control::Welcome { .. }) => tracing::info!("connected to {addr}"),
        Some(Control::Reject { reason }) => bail!("server rejected us: {reason}"),
        other => bail!("unexpected reply {other:?}"),
    }

    // stdout writes happen on a plain thread so a slow player never blocks
    // the network loop.
    let (out_tx, out_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        let mut out = std::io::stdout().lock();
        for frame in out_rx {
            out.write_all(&frame)?;
            out.write_all(HEVC_AUD)?;
            out.flush()?;
        }
        Ok(())
    });

    let mut reasm = Reassembler::default();
    let mut last_recovery: Option<Instant> = None;
    let mut ping = tokio::time::interval(Duration::from_secs(1));
    // First report after a full period, not immediately.
    let mut report = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(2),
        Duration::from_secs(2),
    );
    let (mut frames, mut bytes, mut keys, mut lost, mut dropped_out) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut rtt_ms = f64::NAN;
    let mut last_report = Instant::now();
    let mut seq = 0u32;

    let result: Result<()> = loop {
        // At start (or after loss) keep asking until a key frame shows up.
        if reasm.waiting_for_key() && last_recovery.is_none_or(|t| t.elapsed() >= RECOVERY_THROTTLE)
        {
            last_recovery = Some(Instant::now());
            ctl_tx
                .send(&Control::RecoveryRequest {
                    monitor_id: headset_workspaces_protocol::MonitorId(0),
                })
                .await?;
        }
        tokio::select! {
            m = media.recv() => {
                let Media::Video(p) = (match m { Ok(m) => m, Err(e) => break Err(e) }) else { continue };
                let mut player_gone = false;
                reasm.push_with(p, |ev| match ev {
                    Reassembled::Frame(f) => {
                        let (len, key) = (f.data.len() as u64, f.key);
                        match out_tx.try_send(f.data) {
                            Ok(()) => {
                                frames += 1;
                                bytes += len;
                                keys += key as u64;
                                true
                            }
                            // Refused: the reassembler holds back P-frames until an IDR.
                            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                                dropped_out += 1;
                                false
                            }
                            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                                player_gone = true;
                                false
                            }
                        }
                    }
                    Reassembled::NeedKeyFrame { lost_frames } => {
                        lost += lost_frames as u64;
                        tracing::warn!("lost {lost_frames} frame(s), waiting for IDR");
                        true
                    }
                });
                if player_gone || writer.is_finished() {
                    tracing::info!("player closed");
                    ctl_tx.close("player closed");
                    break Ok(());
                }
            }
            msg = ctl_rx.recv() => match msg {
                Ok(Some(Control::Pong { client_time, .. })) => {
                    rtt_ms = (now_us(start) - client_time) as f64 / 1e3;
                }
                Ok(Some(Control::Layout { monitors })) => tracing::info!("layout: {monitors:?}"),
                Ok(Some(other)) => tracing::debug!("ignoring {other:?}"),
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            },
            _ = ping.tick() => {
                seq += 1;
                ctl_tx.send(&Control::Ping { seq, client_time: now_us(start) }).await?;
            }
            _ = report.tick() => {
                let secs = last_report.elapsed().as_secs_f64();
                last_report = Instant::now();
                tracing::info!(
                    "{:.1} fps, {:.2} Mbit/s, key {keys}, lost {lost}, player drops {dropped_out}, rtt {rtt_ms:.1} ms",
                    frames as f64 / secs,
                    bytes as f64 * 8.0 / secs / 1e6,
                );
                (frames, bytes, keys) = (0, 0, 0);
            }
        }
    };
    drop(out_tx);
    let _ = writer.join();
    result
}
