//! Network server (M1): one client at a time, one VR monitor.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Result, bail};
use headset_workspaces_protocol::video::packetize;
use headset_workspaces_protocol::{Control, MonitorId, MonitorInfo, PROTOCOL_VERSION};
use headset_workspaces_transport::{ControlReceiver, ControlSender, MediaChannel, Server, Session};
use tokio::sync::mpsc;

use crate::backend::Mode;
use crate::capture::monotonic_now;
use crate::pairing;
use crate::physical::PhysicalOff;
use crate::pipeline::{EncodedFrame, Pipeline, PipelineConfig, Started};

/// `disable_physical`: turn physical monitors off while a client is
/// connected (their workspaces move to the VR monitor and back).
pub async fn serve(
    listen: SocketAddr,
    cfg: PipelineConfig,
    token: String,
    disable_physical: bool,
) -> Result<()> {
    let server = Server::bind(listen)?;
    tracing::info!("listening on {} (QUIC/UDP)", server.local_addr()?);
    loop {
        let session = server.accept().await?;
        let peer = session.remote_address();
        tracing::info!("client {peer} connected");
        match run_session(session, cfg.clone(), &token, disable_physical).await {
            Ok(()) => tracing::info!("client {peer} disconnected"),
            Err(e) => tracing::warn!("client {peer}: {e:#}"),
        }
    }
}

/// The only monitor until M4 (multiple slots).
const VR1: MonitorId = MonitorId(0);

fn now_us() -> u64 {
    monotonic_now().as_micros() as u64
}

async fn reject(ctl_tx: &mut ControlSender, reason: &str) -> Result<()> {
    ctl_tx
        .send(&Control::Reject {
            reason: reason.to_owned(),
        })
        .await?;
    ctl_tx.finish().await; // make sure the client actually reads the reason
    bail!("rejected: {reason}")
}

async fn run_session(
    session: Session,
    cfg: PipelineConfig,
    token: &str,
    disable_physical: bool,
) -> Result<()> {
    let (media, mut ctl_tx, mut ctl_rx) = session.split();

    match tokio::time::timeout(Duration::from_secs(5), ctl_rx.recv()).await {
        Ok(Ok(Some(Control::Hello {
            protocol_version,
            token: given,
            capabilities,
        }))) => {
            if protocol_version != PROTOCOL_VERSION {
                let reason =
                    format!("protocol {protocol_version}, server speaks {PROTOCOL_VERSION}");
                return reject(&mut ctl_tx, &reason).await;
            }
            // Before anything visible happens on the desktop.
            if !pairing::matches(token, &given) {
                return reject(&mut ctl_tx, "invalid pairing token").await;
            }
            tracing::info!("hello: {capabilities:?}");
            ctl_tx
                .send(&Control::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    server_time: now_us(),
                })
                .await?;
        }
        Ok(Ok(other)) => bail!("expected Hello, got {other:?}"),
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!("no Hello within 5 s"),
    }

    // Small queue: if the network can't keep up we'd rather drop (→ IDR)
    // than let latency pile up (TZ §6).
    let (tx, rx) = mpsc::channel(2);
    let (layouts_tx, layouts) = mpsc::unbounded_channel();
    let pipeline =
        tokio::task::spawn_blocking(move || Pipeline::start(cfg, tx, layouts_tx)).await??;
    // Only once VR-1 exists, so the desktop always has a monitor.
    let physical = if disable_physical {
        match tokio::task::spawn_blocking(PhysicalOff::disable_all).await? {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("couldn't turn physical monitors off: {e:#}");
                None
            }
        }
    } else {
        None
    };

    let result = stream(&media, &mut ctl_tx, &mut ctl_rx, &pipeline, rx, layouts).await;
    // Every exit path ends here: stop capture and remove the monitor (TZ
    // §4.2) on a blocking thread — joining the pipeline can take a frame.
    // Physical monitors back on (and workspaces back) before VR-1 goes.
    tokio::task::spawn_blocking(move || {
        drop(physical);
        drop(pipeline);
    })
    .await?;
    result
}

fn layout(s: &Started) -> Control {
    Control::Layout {
        monitors: vec![MonitorInfo {
            id: VR1,
            name: "VR-1".into(),
            width: s.width,
            height: s.height,
            refresh_mhz: s.refresh_mhz,
            scale_milli: (s.scale * 1000.0).round() as u32,
            x: s.position.x,
            y: s.position.y,
        }],
    }
}

async fn stream(
    media: &MediaChannel,
    ctl_tx: &mut ControlSender,
    ctl_rx: &mut ControlReceiver,
    pipeline: &Pipeline,
    mut rx: mpsc::Receiver<EncodedFrame>,
    mut layouts: mpsc::UnboundedReceiver<Started>,
) -> Result<()> {
    let mut frame_id = 0u32;
    let (mut sent_frames, mut sent_bytes, mut last_report) =
        (0u64, 0u64, tokio::time::Instant::now());
    loop {
        tokio::select! {
            // Listed first: a new Layout must reach the client before frames
            // of the new size do.
            biased;
            started = layouts.recv() => {
                let Some(started) = started else { bail!("video pipeline stopped") };
                tracing::info!("VR-1 = {} {}x{} scale {}", started.output.0, started.width, started.height, started.scale);
                ctl_tx.send(&layout(&started)).await?;
            }
            frame = rx.recv() => {
                let Some(f) = frame else { bail!("video pipeline stopped") };
                let max = media.max_datagram();
                for m in packetize(VR1, frame_id, f.timestamp_us, f.key, &f.data, max) {
                    media.send(&m)?;
                }
                frame_id = frame_id.wrapping_add(1);
                sent_frames += 1;
                sent_bytes += f.data.len() as u64;
                if last_report.elapsed() >= Duration::from_secs(5) {
                    let secs = last_report.elapsed().as_secs_f64();
                    tracing::info!(
                        "sent {:.1} fps, {:.2} Mbit/s, rtt {:.1} ms",
                        sent_frames as f64 / secs,
                        sent_bytes as f64 * 8.0 / secs / 1e6,
                        media.rtt().as_secs_f64() * 1e3
                    );
                    (sent_frames, sent_bytes, last_report) = (0, 0, tokio::time::Instant::now());
                }
            }
            msg = ctl_rx.recv() => match msg? {
                Some(Control::RecoveryRequest { .. }) => {
                    tracing::debug!("recovery requested → IDR");
                    pipeline.request_idr();
                }
                Some(Control::Ping { seq, client_time }) => {
                    ctl_tx.send(&Control::Pong { seq, client_time, server_time: now_us() }).await?;
                }
                Some(Control::SetMode { width, height, refresh_mhz, scale_milli, .. }) => {
                    let scale = scale_milli as f64 / 1000.0;
                    tracing::info!("client asks for {width}x{height}@{} scale {scale}", refresh_mhz / 1000);
                    pipeline.request_mode(Mode { width, height, refresh_mhz }, scale);
                }
                Some(other) => tracing::debug!("ignoring {other:?}"),
                None => return Ok(()),
            },
            r = media.closed() => return r,
        }
    }
}
