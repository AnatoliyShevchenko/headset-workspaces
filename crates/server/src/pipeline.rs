//! One VR monitor's video pipeline on its own thread (TZ §8 threading):
//! headless output + keep-alive → capture → encode → bounded channel.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use headset_workspaces_protocol::video::hevc_is_idr;
use tokio::sync::mpsc;

use crate::backend::{CompositorBackend, Mode, OutputName, Position, hyprland::HyprlandBackend};
use crate::capture::{BufferKind, Capturer};
use crate::encode::{EncoderConfig, RateControl, VaapiEncoder};
use crate::{cleanup, keepalive::KeepAlive};

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub mode: Mode,
    /// Hyprland scale of the headless output.
    pub scale: f64,
    pub peak_kbps: u32,
    pub quality: u32,
}

#[derive(Debug)]
pub struct EncodedFrame {
    /// One access unit, Annex B.
    pub data: Vec<u8>,
    /// Capture time, µs on the server's CLOCK_MONOTONIC.
    pub timestamp_us: u64,
    pub key: bool,
}

/// What the pipeline reports once the monitor exists.
#[derive(Debug, Clone)]
pub struct Started {
    pub output: OutputName,
    pub width: u32,
    pub height: u32,
    pub position: Position,
}

pub struct Pipeline {
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Pipeline {
    /// Creates the monitor and starts streaming frames into `tx`.
    pub fn start(cfg: PipelineConfig, tx: mpsc::Sender<EncodedFrame>) -> Result<(Self, Started)> {
        let stop = Arc::new(AtomicBool::new(false));
        let force_idr = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = {
            let (stop, force_idr) = (stop.clone(), force_idr.clone());
            std::thread::Builder::new()
                .name("video-VR-1".into())
                .spawn(move || {
                    if let Err(e) = run(cfg, &stop, &force_idr, &tx, &ready_tx) {
                        tracing::error!("video pipeline: {e:#}");
                        let _ = ready_tx.send(Err(e));
                    }
                })?
        };
        let started = ready_rx.recv().context("pipeline thread exited")??;
        Ok((
            Self {
                stop,
                force_idr,
                thread: Some(thread),
            },
            started,
        ))
    }

    /// Next encoded frame will be an IDR.
    pub fn request_idr(&self) {
        self.force_idr.store(true, Ordering::SeqCst);
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // keep-alive keeps frames coming, so the thread sees `stop` within a frame
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    cfg: PipelineConfig,
    stop: &AtomicBool,
    force_idr: &AtomicBool,
    tx: &mpsc::Sender<EncodedFrame>,
    ready: &std::sync::mpsc::Sender<Result<Started>>,
) -> Result<()> {
    let mut backend = HyprlandBackend::connect()?;
    // Directly right of the rightmost output, so the cursor can cross over.
    let x = backend
        .outputs()?
        .iter()
        .filter(|o| o.enabled)
        .map(|o| o.position.x + o.logical_size().0)
        .max()
        .unwrap_or(0);
    let position = Position { x, y: 0 };
    let output = backend.create_virtual_output(cfg.mode, position, cfg.scale)?;
    cleanup::track(&output);
    let result = stream(&cfg, &output, position, stop, force_idr, tx, ready);
    cleanup::remove(&output);
    result
}

fn stream(
    cfg: &PipelineConfig,
    output: &OutputName,
    position: Position,
    stop: &AtomicBool,
    force_idr: &AtomicBool,
    tx: &mpsc::Sender<EncodedFrame>,
    ready: &std::sync::mpsc::Sender<Result<Started>>,
) -> Result<()> {
    let _keepalive = KeepAlive::start(&output.0)?;
    let mut cap = Capturer::new(&output.0, BufferKind::DmaBuf)?;
    let device = cap.device_path().context("no DMA-BUF device")?.to_owned();
    let (width, height) = (cap.constraints().width, cap.constraints().height);
    let mut enc = VaapiEncoder::new(
        &device,
        EncoderConfig {
            width,
            height,
            fps: cfg.mode.refresh_mhz / 1000,
            bitrate_kbps: cfg.peak_kbps,
            rate_control: RateControl::Qvbr,
            target_kbps: None,
            quality: Some(cfg.quality),
        },
    )?;
    tracing::info!(
        "{} streaming {width}x{height} HEVC {:?} q{} peak {} kbps",
        output.0,
        enc.rate_control(),
        cfg.quality,
        cfg.peak_kbps
    );
    let _ = ready.send(Ok(Started {
        output: output.clone(),
        width,
        height,
        position,
    }));

    let mut stats = StageStats::default();
    while !stop.load(Ordering::SeqCst) {
        let t_wait = std::time::Instant::now();
        let f = match cap.finish() {
            Ok(f) => f,
            Err(_) if stop.load(Ordering::SeqCst) => break,
            Err(e) => return Err(e),
        };
        let waited = t_wait.elapsed();
        // Next frame goes into the other buffer while we encode this one.
        cap.begin();
        let idr = force_idr.swap(false, Ordering::SeqCst);
        let t_enc = std::time::Instant::now();
        let packets = enc.encode(
            &cap.dmabuf().context("no dmabuf")?,
            f.ready.as_micros() as i64,
            idr,
        )?;
        stats.add(waited, t_enc.elapsed());
        let data: Vec<u8> = packets.into_iter().flat_map(|p| p.data).collect();
        if data.is_empty() {
            continue;
        }
        let frame = EncodedFrame {
            key: hevc_is_idr(&data),
            timestamp_us: f.ready.as_micros() as u64,
            data,
        };
        match tx.try_send(frame) {
            Ok(()) => {}
            // Network side is behind: dropping a P-frame breaks the reference
            // chain, so the next frame must be an IDR.
            Err(mpsc::error::TrySendError::Full(_)) => {
                stats.queue_drops += 1;
                force_idr.store(true, Ordering::SeqCst);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
        stats.maybe_report(&output.0);
    }
    Ok(())
}

/// Per-stage timing, logged every 5 s: where does a frame's time go?
#[derive(Default)]
struct StageStats {
    since: Option<std::time::Instant>,
    /// Time blocked in capture() waiting for Hyprland's next frame, ms.
    wait_ms: Vec<f64>,
    /// encode() call (import + NV12 conversion + HEVC), ms.
    encode_ms: Vec<f64>,
    queue_drops: u32,
}

impl StageStats {
    fn add(&mut self, wait: std::time::Duration, encode: std::time::Duration) {
        self.since.get_or_insert_with(std::time::Instant::now);
        self.wait_ms.push(wait.as_secs_f64() * 1e3);
        self.encode_ms.push(encode.as_secs_f64() * 1e3);
    }

    fn maybe_report(&mut self, output: &str) {
        let Some(since) = self.since else { return };
        let secs = since.elapsed().as_secs_f64();
        if secs < 5.0 {
            return;
        }
        let pct = |v: &mut Vec<f64>, q: f64| {
            v.sort_by(f64::total_cmp);
            v.get((v.len().saturating_sub(1) as f64 * q).round() as usize)
                .copied()
                .unwrap_or(f64::NAN)
        };
        tracing::info!(
            "{output}: {:.1} fps captured; wait for frame p50 {:.1} / p95 {:.1} ms; encode p50 {:.1} / p95 {:.1} ms; queue drops {}",
            self.wait_ms.len() as f64 / secs,
            pct(&mut self.wait_ms, 0.5),
            pct(&mut self.wait_ms, 0.95),
            pct(&mut self.encode_ms, 0.5),
            pct(&mut self.encode_ms, 0.95),
            self.queue_drops,
        );
        *self = Self::default();
    }
}
