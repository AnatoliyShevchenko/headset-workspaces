//! Network server (M1): one client at a time, one VR monitor.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Result, bail};
use headset_workspaces_protocol::video::packetize;
use headset_workspaces_protocol::{Control, MonitorId, MonitorInfo, PROTOCOL_VERSION};
use headset_workspaces_transport::{Server, Session};
use tokio::sync::mpsc;

use crate::capture::monotonic_now;
use crate::pipeline::{Pipeline, PipelineConfig};

pub async fn serve(listen: SocketAddr, cfg: PipelineConfig) -> Result<()> {
    let server = Server::bind(listen)?;
    tracing::info!("listening on {} (QUIC/UDP)", server.local_addr()?);
    loop {
        let session = server.accept().await?;
        let peer = session.remote_address();
        tracing::info!("client {peer} connected");
        match run_session(session, cfg.clone()).await {
            Ok(()) => tracing::info!("client {peer} disconnected"),
            Err(e) => tracing::warn!("client {peer}: {e:#}"),
        }
    }
}

fn now_us() -> u64 {
    monotonic_now().as_micros() as u64
}

async fn run_session(session: Session, cfg: PipelineConfig) -> Result<()> {
    let (media, mut ctl_tx, mut ctl_rx) = session.split();

    match tokio::time::timeout(Duration::from_secs(5), ctl_rx.recv()).await {
        Ok(Ok(Some(Control::Hello {
            protocol_version,
            capabilities,
        }))) => {
            if protocol_version != PROTOCOL_VERSION {
                let reason =
                    format!("protocol {protocol_version}, server speaks {PROTOCOL_VERSION}");
                ctl_tx
                    .send(&Control::Reject {
                        reason: reason.clone(),
                    })
                    .await?;
                bail!("rejected: {reason}");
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
    let (tx, mut rx) = mpsc::channel(2);
    let refresh_mhz = cfg.mode.refresh_mhz;
    let (pipeline, started) =
        tokio::task::spawn_blocking(move || Pipeline::start(cfg, tx)).await??;
    let monitor = MonitorId(0);
    ctl_tx
        .send(&Control::Layout {
            monitors: vec![MonitorInfo {
                id: monitor,
                name: "VR-1".into(),
                width: started.width,
                height: started.height,
                refresh_mhz,
                x: started.position.x,
                y: started.position.y,
            }],
        })
        .await?;
    tracing::info!("VR-1 = {}", started.output.0);

    let mut frame_id = 0u32;
    let (mut sent_frames, mut sent_bytes, mut last_report) =
        (0u64, 0u64, tokio::time::Instant::now());
    let result: Result<()> = 'session: loop {
        tokio::select! {
            frame = rx.recv() => {
                let Some(f) = frame else { break Err(anyhow::anyhow!("video pipeline stopped")) };
                let max = media.max_datagram();
                for m in packetize(monitor, frame_id, f.timestamp_us, f.key, &f.data, max) {
                    if let Err(e) = media.send(&m) {
                        break 'session Err(e);
                    }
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
            msg = ctl_rx.recv() => match msg {
                Ok(Some(Control::RecoveryRequest { .. })) => {
                    tracing::debug!("recovery requested → IDR");
                    pipeline.request_idr();
                }
                Ok(Some(Control::Ping { seq, client_time })) => {
                    ctl_tx.send(&Control::Pong { seq, client_time, server_time: now_us() }).await?;
                }
                Ok(Some(other)) => tracing::debug!("ignoring {other:?}"),
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            },
            r = media.closed() => break r,
        }
    };
    // Stops capture and removes the monitor (TZ §4.2 disconnect).
    tokio::task::spawn_blocking(move || drop(pipeline)).await?;
    result
}
