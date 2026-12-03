//! Network → MediaCodec → the quad layer's Surface (TZ §7.2). Decoded
//! frames go straight to the system compositor; we never touch pixels.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::Server;
use headset_workspaces_protocol::video::Frame;
use headset_workspaces_protocol::{Capabilities, Codec};
use headset_workspaces_transport::client::{ClientConfig, Delivery, resolve, run_client};
use log::{error, info, warn};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;
use ndk::native_window::NativeWindow;

/// The network side starts right away; the decoder is attached once the
/// main thread has a Surface of the size the server announced (`Layout`).
/// Stops its threads on drop.
pub struct Video {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    layout: Receiver<(u32, u32)>,
    frames: Option<Receiver<Frame>>,
}

impl Drop for Video {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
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
        let (layout_tx, layout) = sync_channel::<(u32, u32)>(4);
        let network = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("network".into())
                .spawn(move || network_loop(cfg, tx, layout_tx, &stop))?
        };
        Ok(Self {
            stop,
            threads: vec![network],
            layout,
            frames: Some(frames),
        })
    }

    /// Size of VR-1 once the server has sent its layout (latest wins).
    pub fn layout(&self) -> Option<(u32, u32)> {
        self.layout.try_iter().last()
    }

    /// Starts decoding into `window` (the swapchain's Surface). Once only:
    /// a size change needs a new Surface and decoder (not handled yet).
    pub fn attach_decoder(&mut self, window: NativeWindow, width: u32, height: u32) -> Result<()> {
        let rx = self.frames.take().context("decoder already attached")?;
        let stop = self.stop.clone();
        let decoder = std::thread::Builder::new()
            .name("decoder".into())
            .spawn(move || {
                if let Err(e) = decode_loop(window, width, height, rx, &stop) {
                    error!("decoder: {e:#}");
                }
            })?;
        self.threads.push(decoder);
        Ok(())
    }
}

fn network_loop(
    cfg: Server,
    tx: SyncSender<Frame>,
    layout_tx: SyncSender<(u32, u32)>,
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
            let on_layout = |monitors: &[headset_workspaces_protocol::MonitorInfo]| {
                if let Some(m) = monitors.first() {
                    let _ = layout_tx.try_send((m.width, m.height));
                }
            };
            rt.block_on(run_client(client, on_layout, |f| {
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
    window: NativeWindow,
    width: u32,
    height: u32,
    rx: Receiver<Frame>,
    stop: &AtomicBool,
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
        .configure(&format, Some(&window), MediaCodecDirection::Decoder)
        .map_err(|e| anyhow::anyhow!("configure: {e:?}"))?;
    codec.start().map_err(|e| anyhow::anyhow!("start: {e:?}"))?;
    info!("HEVC decoder started {width}x{height}");

    let (mut queued, mut rendered) = (0u64, 0u64);
    let mut last_log = std::time::Instant::now();
    while !stop.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(50)) {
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
                }
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => break,
                Ok(other) => info!("decoder: {other:?}"),
                Err(e) => bail!("dequeue output: {e:?}"),
            }
        }
        if last_log.elapsed() >= Duration::from_secs(5) {
            info!("decoder: queued {queued}, rendered {rendered}");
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
