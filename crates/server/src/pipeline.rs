//! One VR monitor's video pipeline on its own thread (TZ §8 threading):
//! headless output + keep-alive → capture → encode → bounded channel.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use headset_workspaces_protocol::MonitorId;
use headset_workspaces_protocol::video::hevc_is_idr;
use tokio::sync::mpsc;

use crate::backend::{CompositorBackend, Mode, OutputName, Position, hyprland::HyprlandBackend};
use crate::capture::{BufferKind, Capturer};
use crate::encode::{EncoderConfig, RateControl, VaapiEncoder};
use crate::{cleanup, keepalive::KeepAlive};

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Slot: VR-1 is 0, VR-2 is 1, …
    pub id: MonitorId,
    /// Where the session places it in the compositor layout.
    pub position: Position,
    pub mode: Mode,
    /// Hyprland scale of the headless output.
    pub scale: f64,
    pub peak_kbps: u32,
    pub quality: u32,
}

#[derive(Debug)]
pub struct EncodedFrame {
    pub monitor: MonitorId,
    /// One access unit, Annex B.
    pub data: Vec<u8>,
    /// Capture time, µs on the server's CLOCK_MONOTONIC.
    pub timestamp_us: u64,
    pub key: bool,
}

/// What the pipeline reports each time the monitor (re)starts streaming:
/// at start and after every reconfiguration.
#[derive(Debug, Clone)]
pub struct Started {
    pub id: MonitorId,
    pub output: OutputName,
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub scale: f64,
    pub position: Position,
}

/// A requested reconfiguration (mode, scale, layout position), applied
/// between frames.
type Reconfigure = Arc<Mutex<Option<(Mode, f64, Position)>>>;

pub struct Pipeline {
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    reconfigure: Reconfigure,
    /// Encoder bitrate ceiling, kbit/s (adapted to the link).
    peak_kbps: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
    output: OutputName,
}

impl Pipeline {
    /// Creates the monitor and starts streaming frames into `tx`. Every
    /// (re)start of the stream, the first included, is reported on `layouts`.
    pub fn start(
        cfg: PipelineConfig,
        tx: mpsc::Sender<EncodedFrame>,
        layouts: mpsc::UnboundedSender<Started>,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let force_idr = Arc::new(AtomicBool::new(false));
        let reconfigure: Reconfigure = Arc::default();
        let peak_kbps = Arc::new(AtomicU32::new(cfg.peak_kbps));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = {
            let ctl = Control {
                stop: stop.clone(),
                force_idr: force_idr.clone(),
                reconfigure: reconfigure.clone(),
                peak_kbps: peak_kbps.clone(),
            };
            std::thread::Builder::new()
                .name(format!("video-VR-{}", cfg.id.0 + 1))
                .spawn(move || {
                    if let Err(e) = run(cfg, &ctl, &tx, &layouts, &ready_tx) {
                        if !cleanup::shutting_down() {
                            tracing::error!("video pipeline: {e:#}");
                        }
                        let _ = ready_tx.send(Err(e));
                    }
                })?
        };
        let output = ready_rx.recv().context("pipeline thread exited")??;
        Ok(Self {
            stop,
            force_idr,
            reconfigure,
            peak_kbps,
            thread: Some(thread),
            output,
        })
    }

    /// The compositor's name of this monitor (`HEADLESS-N`).
    pub fn output(&self) -> &OutputName {
        &self.output
    }

    /// New bitrate ceiling: the encoder restarts with it (a key frame),
    /// capture and monitor stay.
    pub fn set_peak_kbps(&self, kbps: u32) {
        self.peak_kbps.store(kbps, Ordering::SeqCst);
    }

    /// Next encoded frame will be an IDR.
    pub fn request_idr(&self) {
        self.force_idr.store(true, Ordering::SeqCst);
    }

    /// Switches the monitor to `mode`/`scale`/`position` in place (it isn't
    /// recreated, so windows and workspaces stay); a new `Started` follows.
    pub fn request_reconfigure(&self, mode: Mode, scale: f64, position: Position) {
        *self.reconfigure.lock().unwrap_or_else(|e| e.into_inner()) = Some((mode, scale, position));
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

/// The pipeline thread's view of the controls.
struct Control {
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    reconfigure: Reconfigure,
    peak_kbps: Arc<AtomicU32>,
}

fn run(
    cfg: PipelineConfig,
    ctl: &Control,
    tx: &mpsc::Sender<EncodedFrame>,
    layouts: &mpsc::UnboundedSender<Started>,
    ready: &std::sync::mpsc::Sender<Result<OutputName>>,
) -> Result<()> {
    let mut backend = HyprlandBackend::connect()?;
    let output = backend.create_virtual_output(cfg.mode, cfg.position, cfg.scale)?;
    cleanup::track(&output);
    let result = stream(&cfg, &mut backend, &output, ctl, tx, layouts, ready);
    cleanup::remove(&output);
    result
}

fn stream(
    cfg: &PipelineConfig,
    backend: &mut HyprlandBackend,
    output: &OutputName,
    ctl: &Control,
    tx: &mpsc::Sender<EncodedFrame>,
    layouts: &mpsc::UnboundedSender<Started>,
    ready: &std::sync::mpsc::Sender<Result<OutputName>>,
) -> Result<()> {
    let _keepalive = KeepAlive::start(&output.0)?;
    let (mut mode, mut scale, mut position) = (cfg.mode, cfg.scale, cfg.position);
    let mut ready = Some(ready);
    // Recent capture restarts, to give up on an output that keeps failing.
    let mut reopens: Vec<std::time::Instant> = Vec::new();
    loop {
        let (mut cap, width, height) = open_capture(output, mode)?;
        let device = cap.device_path().context("no DMA-BUF device")?.to_owned();
        let encoder = |kbps: u32| {
            VaapiEncoder::new(
                &device,
                EncoderConfig {
                    width,
                    height,
                    fps: mode.refresh_mhz / 1000,
                    bitrate_kbps: kbps,
                    rate_control: RateControl::Qvbr,
                    target_kbps: None,
                    quality: Some(cfg.quality),
                },
            )
        };
        let mut peak = ctl.peak_kbps.load(Ordering::SeqCst);
        let mut enc = encoder(peak)?;
        tracing::info!(
            "{} streaming {width}x{height} (scale {scale}) at {},{} HEVC {:?} q{} peak {} kbps",
            output.0,
            position.x,
            position.y,
            enc.rate_control(),
            cfg.quality,
            peak
        );
        let _ = layouts.send(Started {
            id: cfg.id,
            output: output.clone(),
            width,
            height,
            refresh_mhz: mode.refresh_mhz,
            scale,
            position,
        });
        if let Some(r) = ready.take() {
            let _ = r.send(Ok(output.clone()));
        }

        let next = loop {
            match encode_until_reconfigure(cfg.id, &mut cap, &mut enc, output, ctl, tx, peak)? {
                // Only the bitrate: a new encoder, same capture.
                Next::Rate(kbps) => {
                    drop(enc);
                    peak = kbps;
                    enc = encoder(peak)?;
                    tracing::info!("{}: bitrate ceiling {peak} kbps", output.0);
                }
                other => break other,
            }
        };
        let next = match next {
            Next::Rate(_) => unreachable!("handled above"),
            Next::Stop => return Ok(()),
            Next::Reconfigure(m, s, p) => (m, s, p),
            // Hyprland sometimes changes the buffer constraints once more
            // after a mode change has settled: a new session fixes it.
            Next::Reopen { error: e, frames } => {
                if cleanup::shutting_down() {
                    return Ok(()); // our output was just removed
                }
                reopens.retain(|t| t.elapsed() < std::time::Duration::from_secs(10));
                reopens.push(std::time::Instant::now());
                if reopens.len() > 5 {
                    bail!("capture keeps failing: {e:#}");
                }
                // Right after an output appears or changes mode, Hyprland
                // settles its buffer constraints once more: expected.
                if frames == 0 {
                    tracing::debug!("{}: {e:#}; capture reopened", output.0);
                } else {
                    tracing::warn!("{}: {e:#}; restarting capture", output.0);
                }
                drop(enc);
                drop(cap);
                continue;
            }
        };
        // Free the capture buffers before the output changes size.
        drop(enc);
        drop(cap);
        (mode, scale, position) = next;
        tracing::info!(
            "{} → {}x{}@{} scale {scale} at {},{}",
            output.0,
            mode.width,
            mode.height,
            mode.refresh_mhz / 1000,
            position.x,
            position.y
        );
        backend.configure_output(output, mode, position, scale)?;
    }
}

/// Opens a capture session once the output has the expected size (a mode
/// change reaches the compositor's capture constraints asynchronously).
fn open_capture(output: &OutputName, mode: Mode) -> Result<(Capturer, u32, u32)> {
    for _ in 0..20 {
        let cap = Capturer::new(&output.0, BufferKind::DmaBuf)?;
        let (w, h) = (cap.constraints().width, cap.constraints().height);
        // Buffers follow the output transform; a VR monitor isn't rotated.
        if (w, h) == (mode.width, mode.height) {
            return Ok((cap, w, h));
        }
        tracing::debug!(
            "{} still {w}x{h}, waiting for {}x{}",
            output.0,
            mode.width,
            mode.height
        );
        drop(cap);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let cap = Capturer::new(&output.0, BufferKind::DmaBuf)?;
    let (w, h) = (cap.constraints().width, cap.constraints().height);
    tracing::warn!(
        "{} is {w}x{h}, not the requested {}x{}",
        output.0,
        mode.width,
        mode.height
    );
    Ok((cap, w, h))
}

/// Why streaming into one capture session ended.
enum Next {
    Stop,
    Reconfigure(Mode, f64, Position),
    /// A new bitrate ceiling, kbit/s.
    Rate(u32),
    /// The capture session failed (e.g. buffer constraints changed) after
    /// this many frames.
    Reopen {
        error: anyhow::Error,
        frames: u64,
    },
}

/// Streams frames until `stop`, a reconfiguration request or a capture
/// failure.
fn encode_until_reconfigure(
    id: MonitorId,
    cap: &mut Capturer,
    enc: &mut VaapiEncoder,
    output: &OutputName,
    ctl: &Control,
    tx: &mpsc::Sender<EncodedFrame>,
    peak: u32,
) -> Result<Next> {
    let mut stats = StageStats::default();
    let mut frames = 0u64;
    loop {
        if ctl.stop.load(Ordering::SeqCst) {
            return Ok(Next::Stop);
        }
        if let Some((m, s, p)) = ctl
            .reconfigure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            return Ok(Next::Reconfigure(m, s, p));
        }
        let want = ctl.peak_kbps.load(Ordering::SeqCst);
        if want != peak {
            return Ok(Next::Rate(want));
        }
        let t_wait = std::time::Instant::now();
        let f = match cap.finish() {
            Ok(f) => f,
            Err(_) if ctl.stop.load(Ordering::SeqCst) => return Ok(Next::Stop),
            Err(error) => return Ok(Next::Reopen { error, frames }),
        };
        frames += 1;
        let waited = t_wait.elapsed();
        // Next frame goes into the other buffer while we encode this one.
        cap.begin();
        // The network side is behind (a slow reliable link): skip this
        // frame rather than encode one that would only wait — the next
        // encoded frame references the last sent one, so nothing breaks.
        if tx.capacity() == 0 {
            stats.skipped += 1;
            stats.maybe_report(&output.0);
            continue;
        }
        let idr = ctl.force_idr.swap(false, Ordering::SeqCst);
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
            monitor: id,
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
                ctl.force_idr.store(true, Ordering::SeqCst);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Ok(Next::Stop),
        }
        stats.maybe_report(&output.0);
    }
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
    skipped: u32,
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
            "{output}: {:.1} fps captured; wait for frame p50 {:.1} / p95 {:.1} ms; encode p50 {:.1} / p95 {:.1} ms; queue drops {}, skipped {}",
            self.wait_ms.len() as f64 / secs,
            pct(&mut self.wait_ms, 0.5),
            pct(&mut self.wait_ms, 0.95),
            pct(&mut self.encode_ms, 0.5),
            pct(&mut self.encode_ms, 0.95),
            self.queue_drops,
            self.skipped,
        );
        *self = Self::default();
    }
}
