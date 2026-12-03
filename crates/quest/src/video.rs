//! Network → MediaCodec → the quad layer's Surface (TZ §7.2). Decoded
//! frames go straight to the system compositor; we never touch pixels.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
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
/// Over a slow relayed link (economy mode) pauses of a second are normal:
/// keep showing the last frame longer.
const STALE_AFTER_SLOW: Duration = Duration::from_secs(5);

/// VR monitors this client can show (the server may allow fewer).
pub const MAX_MONITORS: u8 = 3;

/// The network side starts right away; a decoder per VR monitor is attached
/// once the main thread has a Surface of the size the server announced
/// (`Layout`), replaced when that size changes, detached when the monitor
/// goes. Stops its threads on drop.
pub struct Video {
    stop: Arc<AtomicBool>,
    /// The user sees the app (headset on, app in front): only then are we
    /// connected. Otherwise the server would keep the physical monitors
    /// off for a headset lying on the table (TZ §7.5).
    active: Arc<AtomicBool>,
    /// The current session is in economy mode (slow link).
    slow: Arc<AtomicBool>,
    network: Option<JoinHandle<()>>,
    decoders: HashMap<MonitorId, Decoder>,
    /// Where the network thread sends each monitor's frames.
    routes: Routes,
    layout: Receiver<Vec<MonitorInfo>>,
    commands: UnboundedSender<Control>,
}

type Routes = Arc<Mutex<HashMap<MonitorId, SyncSender<Frame>>>>;

/// A decoder thread; joining it hands its frame queue back.
struct Decoder {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Receiver<Frame>>,
    last_frame: Arc<LastFrame>,
}

impl Decoder {
    fn stop(self) -> Result<Receiver<Frame>> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread
            .join()
            .map_err(|_| anyhow::anyhow!("decoder thread panicked"))
    }
}

/// Time of the last rendered frame, shared with the decoder thread.
struct LastFrame {
    epoch: Instant,
    /// Milliseconds since `epoch`; 0 = nothing rendered yet.
    ms: AtomicU64,
}

impl LastFrame {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            ms: AtomicU64::new(0),
        }
    }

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

impl Drop for Video {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for (_, d) in self.decoders.drain() {
            let _ = d.stop();
        }
        if let Some(n) = self.network.take() {
            let _ = n.join();
        }
    }
}

impl Video {
    pub fn start(cfg: Server) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let routes: Routes = Arc::default();
        let (layout_tx, layout) = sync_channel::<Vec<MonitorInfo>>(8);
        let (commands, outgoing) = unbounded_channel();
        let active = Arc::new(AtomicBool::new(false));
        let slow = Arc::new(AtomicBool::new(false));
        let network = {
            let (stop, routes) = (stop.clone(), routes.clone());
            let (active, slow) = (active.clone(), slow.clone());
            std::thread::Builder::new()
                .name("network".into())
                .spawn(move || {
                    network_loop(cfg, routes, layout_tx, outgoing, &stop, &active, &slow)
                })?
        };
        Ok(Self {
            stop,
            active,
            slow,
            network: Some(network),
            decoders: HashMap::new(),
            routes,
            layout,
            commands,
        })
    }

    /// Connect while the user sees the app, disconnect otherwise (headset
    /// taken off, standby, system menu): the server then turns the physical
    /// monitors back on right away, and restores the VR setup on return.
    pub fn set_active(&self, active: bool) {
        if self.active.swap(active, Ordering::SeqCst) != active {
            info!(
                "stream {}",
                if active {
                    "wanted: connecting"
                } else {
                    "not visible: disconnecting"
                }
            );
        }
    }

    /// The server's VR monitors as last described (latest wins).
    pub fn layout(&self) -> Option<Vec<MonitorInfo>> {
        self.layout.try_iter().last()
    }

    /// Frames of this monitor are arriving. False before its first frame and
    /// once none has been shown for a second (server gone, network down):
    /// the Surface would otherwise keep a frozen last frame.
    pub fn is_live(&self, id: MonitorId) -> bool {
        let stale_after = if self.slow.load(Ordering::Relaxed) {
            STALE_AFTER_SLOW
        } else {
            STALE_AFTER
        };
        self.decoders
            .get(&id)
            .is_some_and(|d| d.last_frame.age().is_some_and(|age| age < stale_after))
    }

    pub fn set_mode(
        &self,
        id: MonitorId,
        width: u32,
        height: u32,
        refresh_mhz: u32,
        scale_milli: u32,
    ) {
        let _ = self.commands.send(Control::SetMode {
            monitor_id: id,
            width,
            height,
            refresh_mhz,
            scale_milli,
        });
    }

    pub fn add_monitor(&self, width: u32, height: u32, refresh_mhz: u32, scale_milli: u32) {
        let _ = self.commands.send(Control::AddMonitor {
            width,
            height,
            refresh_mhz,
            scale_milli,
        });
    }

    pub fn remove_monitor(&self, id: MonitorId) {
        let _ = self.commands.send(Control::RemoveMonitor { id });
    }

    /// (Re)starts decoding monitor `id` into `window` (its swapchain's
    /// Surface). A previous decoder of that monitor is stopped first and its
    /// frame queue reused.
    pub fn attach_decoder(
        &mut self,
        id: MonitorId,
        window: NativeWindow,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let rx = match self.decoders.remove(&id) {
            Some(d) => d.stop()?,
            None => {
                // A few frames of slack; if the decoder falls behind (or isn't
                // there yet) the client drops and resyncs on an IDR instead of
                // building latency (TZ §6).
                let (tx, rx) = sync_channel::<Frame>(4);
                self.routes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, tx);
                rx
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let last_frame = Arc::new(LastFrame::new());
        let thread = {
            let (stop, global, last) = (stop.clone(), self.stop.clone(), last_frame.clone());
            std::thread::Builder::new()
                .name(format!("decoder-VR-{}", id.0 + 1))
                .spawn(move || {
                    if let Err(e) = decode_loop(&window, width, height, &rx, &stop, &global, &last)
                    {
                        error!("decoder VR-{}: {e:#}", id.0 + 1);
                    }
                    rx
                })?
        };
        self.decoders.insert(
            id,
            Decoder {
                stop,
                thread,
                last_frame,
            },
        );
        // The new decoder needs a key frame to start from.
        let _ = self
            .commands
            .send(Control::RecoveryRequest { monitor_id: id });
        Ok(())
    }

    /// Stops monitor `id`'s decoder (the monitor is gone).
    pub fn detach_decoder(&mut self, id: MonitorId) {
        self.routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(d) = self.decoders.remove(&id) {
            let _ = d.stop();
        }
    }
}

fn network_loop(
    cfg: Server,
    routes: Routes,
    layout_tx: SyncSender<Vec<MonitorInfo>>,
    mut outgoing: UnboundedReceiver<Control>,
    stop: &AtomicBool,
    active: &AtomicBool,
    slow: &AtomicBool,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return error!("tokio: {e}"),
    };
    // Which configured address to try next: back to the first after a
    // session that ended normally, on to the next after a failure.
    let mut next = 0usize;
    while !stop.load(Ordering::SeqCst) {
        if !active.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        // Commands from before a disconnect (e.g. a mode switch) are stale.
        while outgoing.try_recv().is_ok() {}
        let address = cfg.addresses[next % cfg.addresses.len().max(1)].clone();
        let result = (|| -> Result<()> {
            let server = resolve(&address)?;
            let economy = cfg.economy.applies_to(server.ip());
            slow.store(economy, Ordering::Relaxed);
            if economy {
                info!(
                    "{address}: economy mode ({} kbps, {} fps)",
                    cfg.economy.kbps, cfg.economy.fps
                );
            }
            let client = ClientConfig {
                server,
                token: cfg.token.clone(),
                capabilities: Capabilities {
                    decoders: vec![Codec::Hevc],
                    max_monitors: MAX_MONITORS,
                    audio: false,
                    mic: false,
                    max_kbps: if economy { cfg.economy.kbps } else { 0 },
                    max_refresh_mhz: if economy { cfg.economy.fps * 1000 } else { 0 },
                    reliable_video: economy,
                },
            };
            let on_layout = |monitors: &[MonitorInfo]| {
                let _ = layout_tx.try_send(monitors.to_vec());
            };
            rt.block_on(run_client(client, &mut outgoing, on_layout, |id, f| {
                // Frames arrive continuously (server keep-alive), so this ends
                // the session within a frame of going invisible.
                if stop.load(Ordering::SeqCst) || !active.load(Ordering::SeqCst) {
                    return Delivery::Closed;
                }
                // No decoder (yet) for this monitor: drop, resync on its IDR.
                let Some(tx) = routes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id)
                    .cloned()
                else {
                    return Delivery::Busy;
                };
                // Reliable stream: frames come in bursts after a stall and
                // none may be dropped — wait for the decoder instead (that
                // also holds the stream back, so the server skips frames).
                if economy {
                    return match tx.send(f) {
                        Ok(()) => Delivery::Accepted,
                        Err(_) => Delivery::Busy,
                    };
                }
                match Some(tx.try_send(f)) {
                    Some(Ok(())) => Delivery::Accepted,
                    Some(Err(TrySendError::Full(_) | TrySendError::Disconnected(_))) | None => {
                        Delivery::Busy
                    }
                }
            }))
        })();
        match result {
            Ok(()) => {
                info!("session with {address} ended");
                next = 0;
            }
            Err(e) => {
                warn!("{address}: {e:#}");
                next += 1;
            }
        }
        if !stop.load(Ordering::SeqCst) && active.load(Ordering::SeqCst) {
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
