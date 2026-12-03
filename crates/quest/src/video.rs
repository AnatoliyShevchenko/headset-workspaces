//! Network → MediaCodec → the quad layer's Surface (TZ §7.2). Decoded
//! frames go straight to the system compositor; we never touch pixels.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::Server;
use headset_workspaces_protocol::video::Frame;
use headset_workspaces_protocol::{Capabilities, Codec, Control, MonitorId, MonitorInfo};
use headset_workspaces_transport::client::{ClientConfig, Delivery, resolve, run_client};
use log::{error, info, warn};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;
use ndk::native_window::NativeWindow;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// With the server's keep-alive the stream never pauses (60 fps even on a
/// static screen), so a second without frames means the stream is gone.
const STALE_AFTER: Duration = Duration::from_secs(1);

/// The network side starts right away; a decoder is attached once the main
/// thread has a Surface of the size the server announced (`Layout`), and
/// replaced when that size changes. Stops its threads on drop.
pub struct Video {
    stop: Arc<AtomicBool>,
    network: Option<JoinHandle<()>>,
    decoder: Option<Decoder>,
    /// Frame queue while no decoder owns it.
    frames: Option<Receiver<Frame>>,
    layout: Receiver<MonitorInfo>,
    commands: UnboundedSender<Control>,
    /// When the decoder last put a frame on screen.
    last_frame: Arc<LastFrame>,
}

/// Time of the last rendered frame, shared with the decoder thread.
struct LastFrame {
    epoch: Instant,
    /// Milliseconds since `epoch`; 0 = nothing rendered yet.
    ms: AtomicU64,
}

impl LastFrame {
    fn mark(&self) {
        self.ms.store(
            self.epoch.elapsed().as_millis().max(1) as u64,
            Ordering::Relaxed,
        );
    }

    fn age(&self) -> Option<Duration> {
        match self.ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(
                self.epoch
                    .elapsed()
                    .saturating_sub(Duration::from_millis(ms)),
            ),
        }
    }
}

/// A decoder thread; joining it hands the frame queue back.
struct Decoder {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Receiver<Frame>>,
}

impl Drop for Video {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(d) = self.decoder.take() {
            d.stop.store(true, Ordering::SeqCst);
            let _ = d.thread.join();
        }
        if let Some(n) = self.network.take() {
            let _ = n.join();
        }
    }
}

impl Video {
    pub fn start(cfg: Server) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        // A few frames of slack; if the decoder falls behind (or isn't there
        // yet), the client drops and resyncs on an IDR instead of building
        // latency (TZ §6).
        let (tx, frames) = sync_channel::<Frame>(4);
        let (layout_tx, layout) = sync_channel::<MonitorInfo>(4);
        let (commands, outgoing) = unbounded_channel();
        let network = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("network".into())
                .spawn(move || network_loop(cfg, tx, layout_tx, outgoing, &stop))?
        };
        Ok(Self {
            stop,
            network: Some(network),
            decoder: None,
            frames: Some(frames),
            layout,
            commands,
            last_frame: Arc::new(LastFrame {
                epoch: Instant::now(),
                ms: AtomicU64::new(0),
            }),
        })
    }

    /// Frames are arriving. False before the first frame and once none has
    /// been shown for a second (server gone, network down): the Surface
    /// would otherwise keep showing the last frame as if all were fine.
    pub fn is_live(&self) -> bool {
        self.last_frame.age().is_some_and(|age| age < STALE_AFTER)
    }

    /// VR-1 as the server last described it (latest wins).
    pub fn layout(&self) -> Option<MonitorInfo> {
        self.layout.try_iter().last()
    }

    /// Asks the server to switch VR-1's mode; a new `Layout` follows.
    pub fn set_mode(&self, width: u32, height: u32, refresh_mhz: u32, scale_milli: u32) {
        let _ = self.commands.send(Control::SetMode {
            monitor_id: MonitorId(0),
            width,
            height,
            refresh_mhz,
            scale_milli,
        });
    }

    /// (Re)starts decoding into `window` (the swapchain's Surface). A
    /// previous decoder is stopped first and its frame queue reused.
    pub fn attach_decoder(&mut self, window: NativeWindow, width: u32, height: u32) -> Result<()> {
        let rx = match self.decoder.take() {
            Some(d) => {
                d.stop.store(true, Ordering::SeqCst);
                d.thread
                    .join()
                    .map_err(|_| anyhow::anyhow!("decoder thread panicked"))?
            }
            None => self.frames.take().context("no frame queue")?,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, global, last) = (stop.clone(), self.stop.clone(), self.last_frame.clone());
            std::thread::Builder::new()
                .name("decoder".into())
                .spawn(move || {
                    if let Err(e) = decode_loop(&window, width, height, &rx, &stop, &global, &last)
                    {
                        error!("decoder: {e:#}");
                    }
                    rx
                })?
        };
        self.decoder = Some(Decoder { stop, thread });
        // The new decoder needs a key frame to start from.
        let _ = self.commands.send(Control::RecoveryRequest {
            monitor_id: MonitorId(0),
        });
        Ok(())
    }
}

fn network_loop(
    cfg: Server,
    tx: SyncSender<Frame>,
    layout_tx: SyncSender<MonitorInfo>,
    mut outgoing: UnboundedReceiver<Control>,
    stop: &AtomicBool,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return error!("tokio: {e}"),
    };
    while !stop.load(Ordering::SeqCst) {
        let result = (|| -> Result<()> {
            let client = ClientConfig {
                server: resolve(&cfg.address)?,
                token: cfg.token.clone(),
                capabilities: Capabilities {
                    decoders: vec![Codec::Hevc],
                    max_monitors: 1,
                    audio: false,
                    mic: false,
                },
            };
            let on_layout = |monitors: &[MonitorInfo]| {
                if let Some(m) = monitors.first() {
                    let _ = layout_tx.try_send(m.clone());
                }
            };
            rt.block_on(run_client(client, &mut outgoing, on_layout, |f| {
                if stop.load(Ordering::SeqCst) {
                    return Delivery::Closed;
                }
                match tx.try_send(f) {
                    Ok(()) => Delivery::Accepted,
                    Err(TrySendError::Full(_)) => Delivery::Busy,
                    Err(TrySendError::Disconnected(_)) => Delivery::Closed,
                }
            }))
        })();
        match result {
            Ok(()) => info!("session ended"),
            Err(e) => warn!("session: {e:#}"),
        }
        if !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(1)); // then reconnect
        }
    }
}

fn decode_loop(
    window: &NativeWindow,
    width: u32,
    height: u32,
    rx: &Receiver<Frame>,
    stop: &AtomicBool,
    global_stop: &AtomicBool,
    last_frame: &LastFrame,
) -> Result<()> {
    let codec = MediaCodec::from_decoder_type("video/hevc").context("no HEVC decoder")?;
    let mut format = MediaFormat::new();
    format.set_str("mime", "video/hevc");
    format.set_i32("width", width as i32);
    format.set_i32("height", height as i32);
    // Without these the decoder holds several frames back (TZ §7.2).
    format.set_i32("low-latency", 1);
    format.set_i32("vendor.qti-ext-dec-low-latency.enable", 1);
    format.set_i32("priority", 0); // realtime
    codec
        .configure(&format, Some(window), MediaCodecDirection::Decoder)
        .map_err(|e| anyhow::anyhow!("configure: {e:?}"))?;
    codec.start().map_err(|e| anyhow::anyhow!("start: {e:?}"))?;
    info!("HEVC decoder started {width}x{height}");

    let (mut queued, mut rendered, mut skipped) = (0u64, 0u64, 0u64);
    let mut last_log = std::time::Instant::now();
    while !stop.load(Ordering::SeqCst) && !global_stop.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(50)) {
            // A fresh decoder can't use P-frames: the IDR they reference may
            // have gone to the previous decoder during a size change.
            Ok(frame) if queued == 0 && !frame.key => skipped += 1,
            Ok(frame) => {
                feed(&codec, &frame)?;
                queued += 1;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Render whatever is decoded, immediately (no pacing on our side).
        loop {
            match codec.dequeue_output_buffer(Duration::ZERO) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buf)) => {
                    codec
                        .release_output_buffer(buf, true)
                        .map_err(|e| anyhow::anyhow!("release output: {e:?}"))?;
                    rendered += 1;
                    last_frame.mark();
                }
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => break,
                Ok(other) => info!("decoder: {other:?}"),
                Err(e) => bail!("dequeue output: {e:?}"),
            }
        }
        if last_log.elapsed() >= Duration::from_secs(5) {
            info!("decoder: queued {queued}, rendered {rendered}, skipped before IDR {skipped}");
            last_log = std::time::Instant::now();
        }
    }
    let _ = codec.stop();
    Ok(())
}

fn feed(codec: &MediaCodec, frame: &Frame) -> Result<()> {
    let mut input = loop {
        match codec.dequeue_input_buffer(Duration::from_millis(10)) {
            Ok(DequeuedInputBufferResult::Buffer(b)) => break b,
            Ok(DequeuedInputBufferResult::TryAgainLater) => continue,
            Err(e) => bail!("dequeue input: {e:?}"),
        }
    };
    let dst = input.buffer_mut();
    if dst.len() < frame.data.len() {
        bail!(
            "frame of {} bytes doesn't fit input buffer of {}",
            frame.data.len(),
            dst.len()
        );
    }
    for (d, s) in dst.iter_mut().zip(&frame.data) {
        d.write(*s);
    }
    codec
        .queue_input_buffer(input, 0, frame.data.len(), frame.timestamp, 0)
        .map_err(|e| anyhow::anyhow!("queue input: {e:?}"))
}
