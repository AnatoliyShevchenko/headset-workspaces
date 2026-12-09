//! Video client loop shared by the desktop and Quest clients: handshake,
//! reassembly, IDR requests after loss, RTT pings, periodic stats. Only
//! where frames go (a pipe, MediaCodec) differs, so that's the `sink`.

use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use headset_workspaces_protocol::video::{Frame, Reassembled, Reassembler};
use headset_workspaces_protocol::{
    AudioCodec, AudioPacket, Capabilities, Control, DEFAULT_PORT, Media, MonitorId, MonitorInfo,
    PROTOCOL_VERSION,
};

/// Don't ask for IDRs more often than this; one IDR fixes everything.
const RECOVERY_THROTTLE: Duration = Duration::from_millis(250);
const REPORT_EVERY: Duration = Duration::from_secs(2);

/// What the sink did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Accepted,
    /// Couldn't take it now (queue full): dropped, resync on the next IDR.
    Busy,
    /// The consumer is gone: end the session.
    Closed,
}

pub struct ClientConfig {
    pub server: SocketAddr,
    pub token: String,
    pub capabilities: Capabilities,
    /// The server certificate to expect (pinned on first use).
    pub pin: crate::Pin,
    /// Latest "a text field on the desktop has focus" from the server, for
    /// the app to take (`Control::TextFocus`).
    pub text_focus: Option<Arc<Mutex<Option<bool>>>>,
    /// Where to publish the link stats (e.g. for an in-headset overlay),
    /// updated every couple of seconds.
    pub stats: Option<Arc<Mutex<LinkStats>>>,
}

/// The link as the client sees it, over the last report window.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LinkStats {
    pub fps: f32,
    pub mbps: f32,
    /// Ping round trip, ms (NaN before the first pong).
    pub rtt_ms: f32,
    /// Frames lost since the session started.
    pub lost: u64,
    /// Bitrate ceiling the server applies now, kbit/s (0 = not told yet).
    pub limit_kbps: u32,
}

/// How often the link report goes to the server (rate control).
const FEEDBACK_EVERY: Duration = Duration::from_millis(500);
/// The best (lowest) arrival offset is looked for over this long.
const BASELINE_SPAN: Duration = Duration::from_secs(10);

/// What the server needs to adapt the bitrate: losses and how late frames
/// arrive compared with the best case (a queue building up on the path).
#[derive(Default)]
struct Feedback {
    frames: u32,
    lost: u32,
    /// Sum of arrival offsets this window (local µs − server µs).
    offset_sum: i128,
    /// Minimum offset: this bucket and the previous one (each half of
    /// `BASELINE_SPAN`), so old minima expire.
    min_now: Option<i64>,
    min_prev: Option<i64>,
    bucket_since: Option<Instant>,
}

impl Feedback {
    fn frame(&mut self, offset: i64) {
        self.frames += 1;
        self.offset_sum += offset as i128;
        self.min_now = Some(self.min_now.map_or(offset, |m| m.min(offset)));
    }

    fn report(&mut self, rtt_ms: f64) -> headset_workspaces_protocol::Stats {
        let baseline = match (self.min_now, self.min_prev) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let queue_delay_us = match (self.frames, baseline) {
            (0, _) | (_, None) => 0,
            (n, Some(b)) => ((self.offset_sum / n as i128) as i64 - b).max(0) as u32,
        };
        let total = self.frames + self.lost;
        let stats = headset_workspaces_protocol::Stats {
            loss_ppm: if total == 0 {
                0
            } else {
                (self.lost as u64 * 1_000_000 / total as u64) as u32
            },
            rtt_us: if rtt_ms.is_finite() {
                (rtt_ms * 1000.0) as u32
            } else {
                0
            },
            queue_delay_us,
            frames: self.frames,
        };
        let since = *self.bucket_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= BASELINE_SPAN / 2 {
            self.min_prev = self.min_now.take();
            self.bucket_since = Some(Instant::now());
        }
        (self.frames, self.lost, self.offset_sum) = (0, 0, 0);
        stats
    }
}

/// `1.2.3.4`, `1.2.3.4:5`, `::1`, `[::1]:5`, `host`, `host:5`.
pub fn resolve(target: &str) -> Result<SocketAddr> {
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

/// Runs one session until the server or the sink ends it.
/// `outgoing` carries client-initiated control messages (e.g. `SetMode`);
/// `on_layout` gets the server's monitor list (sizes decide the decoder
/// and surface setup); `sink` gets every complete, decodable frame.
/// `mic` carries 10 ms chunks of s16 mono 48 kHz microphone audio to send
/// (while the server has the mic on, see `Control::Mic`); `on_audio` gets
/// the desktop sound (`Control::Audio`).
pub async fn run_client(
    cfg: ClientConfig,
    outgoing: &mut tokio::sync::mpsc::UnboundedReceiver<Control>,
    mut mic: Option<&mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>,
    mut on_audio: impl FnMut(AudioPacket),
    mut on_layout: impl FnMut(&[MonitorInfo]),
    mut sink: impl FnMut(MonitorId, Frame) -> Delivery,
) -> Result<()> {
    let start = Instant::now();
    let now_us = || start.elapsed().as_micros() as u64;
    let session = crate::connect(cfg.server, &cfg.pin).await?;
    let (media, mut ctl_tx, mut ctl_rx) = session.split();
    let reliable = cfg.capabilities.reliable_video;
    let shared_stats = cfg.stats.clone();
    let text_focus = cfg.text_focus.clone();

    ctl_tx
        .send(&Control::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: cfg.token,
            capabilities: cfg.capabilities,
        })
        .await?;
    match ctl_rx.recv().await? {
        Some(Control::Welcome { .. }) => tracing::info!("connected to {}", cfg.server),
        Some(Control::Reject { reason }) => bail!("server rejected us: {reason}"),
        other => bail!("unexpected reply {other:?}"),
    }

    // Economy mode: whole frames on a reliable stream, read by a task (the
    // read can't be a select! branch: dropping it midway loses bytes).
    let (rel_tx, mut rel_rx) = tokio::sync::mpsc::channel::<Media>(2);
    let _reader = reliable.then(|| {
        let media = media.clone();
        AbortOnDrop(tokio::spawn(async move {
            let mut stream = media.accept_reliable().await?;
            while let Some(m) = stream.recv().await? {
                if rel_tx.send(m).await.is_err() {
                    break;
                }
            }
            anyhow::Ok(())
        }))
    });

    // Per monitor: each stream has its own frame ids, losses and IDRs.
    let mut streams: HashMap<MonitorId, Stream> = HashMap::new();
    let mut ping = tokio::time::interval(Duration::from_secs(1));
    let mut report =
        tokio::time::interval_at(tokio::time::Instant::now() + REPORT_EVERY, REPORT_EVERY);
    let mut stats = Stats::default();
    let mut feedback = Feedback::default();
    let mut feedback_tick = tokio::time::interval(FEEDBACK_EVERY);
    let mut seq = 0u32;
    let mut mic_seq = 0u32;
    // Voice: mono, ~32 kbit/s (vs 768 raw).
    let mut mic_encoder =
        opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Voip)?;
    mic_encoder.set_bitrate(opus::Bitrate::Bits(32_000))?;
    // Audio captured before this session is stale.
    if let Some(m) = mic.as_deref_mut() {
        while m.try_recv().is_ok() {}
    }

    loop {
        // At start (or after loss) keep asking until a key frame shows up.
        for (&monitor_id, st) in &mut streams {
            if st.reasm.waiting_for_key()
                && st
                    .last_recovery
                    // An IDR takes a round trip to arrive; don't ask again before.
                    .is_none_or(|t| t.elapsed() >= RECOVERY_THROTTLE.max(media.rtt() * 2))
            {
                st.last_recovery = Some(Instant::now());
                ctl_tx
                    .send(&Control::RecoveryRequest { monitor_id })
                    .await?;
            }
        }
        tokio::select! {
            m = async {
                tokio::select! {
                    m = media.recv() => m,
                    Some(m) = rel_rx.recv() => Ok(m),
                }
            } => {
                let p = match m? {
                    Media::Video(p) => p,
                    Media::Audio(a) => {
                        on_audio(a);
                        continue;
                    }
                    _ => continue,
                };
                let monitor = p.monitor_id;
                let mut closed = false;
                streams.entry(monitor).or_default().reasm.push_with(p, |ev| match ev {
                    Reassembled::Frame(f) => {
                        let (len, key) = (f.data.len() as u64, f.key);
                        feedback.frame(now_us() as i64 - f.timestamp as i64);
                        match sink(monitor, f) {
                            Delivery::Accepted => {
                                stats.frames += 1;
                                stats.bytes += len;
                                stats.keys += key as u64;
                                true
                            }
                            Delivery::Busy => {
                                stats.sink_drops += 1;
                                false
                            }
                            Delivery::Closed => {
                                closed = true;
                                false
                            }
                        }
                    }
                    Reassembled::NeedKeyFrame { lost_frames } => {
                        stats.lost += lost_frames as u64;
                        feedback.lost += lost_frames;
                        tracing::warn!("VR-{}: lost {lost_frames} frame(s), waiting for IDR", monitor.0 + 1);
                        true
                    }
                });
                if closed {
                    tracing::info!("frame consumer closed");
                    ctl_tx.close("consumer closed");
                    return Ok(());
                }
            }
            msg = ctl_rx.recv() => match msg? {
                Some(Control::Pong { client_time, .. }) => {
                    stats.rtt_ms = (now_us() - client_time) as f64 / 1e3;
                }
                Some(Control::TextFocus { active }) => {
                    if let Some(tf) = &text_focus {
                        *tf.lock().unwrap_or_else(|e| e.into_inner()) = Some(active);
                    }
                }
                Some(Control::RateLimit { kbps }) => {
                    tracing::info!("server bitrate limit {kbps} kbps");
                    stats.limit_kbps = kbps;
                }
                Some(Control::Layout { monitors }) => {
                    tracing::info!("layout: {monitors:?}");
                    // Forget removed monitors (late packets would recreate
                    // them, but they stop with the monitor).
                    streams.retain(|id, _| monitors.iter().any(|m| m.id == *id));
                    on_layout(&monitors);
                }
                Some(other) => tracing::debug!("ignoring {other:?}"),
                None => return Ok(()),
            },
            Some(msg) = outgoing.recv() => ctl_tx.send(&msg).await?,
            Some(data) = async {
                match mic.as_deref_mut() {
                    Some(m) => m.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                // 10 ms of s16 mono 48 kHz → one Opus packet.
                let pcm: Vec<i16> = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b))
                    .collect();
                let mut packet = [0u8; 1500];
                match mic_encoder.encode(&pcm, &mut packet) {
                    Ok(n) => {
                        media.send(&Media::Mic(AudioPacket {
                            seq: mic_seq,
                            timestamp: now_us(),
                            codec: AudioCodec::Opus,
                            data: packet[..n].to_vec(),
                        }))?;
                        mic_seq = mic_seq.wrapping_add(1);
                    }
                    Err(e) => tracing::debug!("mic: opus: {e}"),
                }
            }
            _ = ping.tick() => {
                seq += 1;
                ctl_tx.send(&Control::Ping { seq, client_time: now_us() }).await?;
            }
            _ = feedback_tick.tick() => {
                media.send(&Media::Stats(feedback.report(stats.rtt_ms)))?;
            }
            _ = report.tick() => {
                let s = stats.report();
                if let Some(shared) = &shared_stats {
                    *shared.lock().unwrap_or_else(|e| e.into_inner()) = s;
                }
            }
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct Stream {
    reasm: Reassembler,
    last_recovery: Option<Instant>,
}

struct Stats {
    since: Instant,
    frames: u64,
    bytes: u64,
    keys: u64,
    /// Cumulative.
    lost: u64,
    /// Cumulative.
    sink_drops: u64,
    rtt_ms: f64,
    limit_kbps: u32,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            bytes: 0,
            keys: 0,
            lost: 0,
            sink_drops: 0,
            rtt_ms: f64::NAN,
            limit_kbps: 0,
        }
    }
}

impl Stats {
    fn report(&mut self) -> LinkStats {
        let secs = self.since.elapsed().as_secs_f64();
        let link = LinkStats {
            fps: (self.frames as f64 / secs) as f32,
            mbps: (self.bytes as f64 * 8.0 / secs / 1e6) as f32,
            rtt_ms: self.rtt_ms as f32,
            lost: self.lost,
            limit_kbps: self.limit_kbps,
        };
        tracing::info!(
            "{:.1} fps, {:.2} Mbit/s, key {}, lost {}, consumer drops {}, rtt {:.1} ms",
            self.frames as f64 / secs,
            self.bytes as f64 * 8.0 / secs / 1e6,
            self.keys,
            self.lost,
            self.sink_drops,
            self.rtt_ms,
        );
        (self.since, self.frames, self.bytes, self.keys) = (Instant::now(), 0, 0, 0);
        link
    }
}
