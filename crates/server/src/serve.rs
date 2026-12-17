//! Network server: one client at a time, up to `max_monitors` VR monitors
//! (TZ §4.2.1 slots VR-1…VR-N), remembered between sessions.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Result, bail};
use headset_workspaces_protocol::video::packetize;
use headset_workspaces_protocol::{
    Control, Media, MonitorId, MonitorInfo, PROTOCOL_VERSION, PointerEvent,
};
use headset_workspaces_transport::{
    ControlReceiver, ControlSender, MediaChannel, ReliableSender, Server, Session,
};
use tokio::sync::mpsc;

use crate::backend::{
    CompositorBackend, CompositorEvent, Mode, Position, WorkspaceId, hyprland::HyprlandBackend,
};
use crate::capture::monotonic_now;
use crate::pairing;
use crate::physical::PhysicalOff;
use crate::pipeline::{EncodedFrame, Pipeline, PipelineConfig, Started};
use crate::state::{SavedMonitor, State};

/// What a new VR monitor gets unless the client asks otherwise.
#[derive(Debug, Clone)]
pub struct MonitorDefaults {
    pub mode: Mode,
    pub scale: f64,
    pub peak_kbps: u32,
    pub quality: u32,
}

#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub monitor: MonitorDefaults,
    /// Upper bound on VR monitors per session (TZ §2.1: 3 by default).
    pub max_monitors: u8,
    /// Turn physical monitors off while a client is connected (their
    /// workspaces move to the VR monitors and back).
    pub disable_physical: bool,
}

pub async fn serve(listen: SocketAddr, cfg: ServeConfig, token: String) -> Result<()> {
    let identity = pairing::identity()?;
    let server = Server::bind(listen, &identity)?;
    tracing::info!(
        "certificate fingerprint {} (the headset pins it on first connect)",
        headset_workspaces_transport::fingerprint_hex(&identity.fingerprint())
    );
    tracing::info!("listening on {} (QUIC/UDP)", server.local_addr()?);
    let fingerprint = identity.fingerprint();
    // Headsets on the LAN find us by broadcast.
    if let Err(e) = crate::discovery::start(listen.port(), fingerprint) {
        tracing::warn!("discovery: {e:#} (headsets won't find this server by themselves)");
    }
    loop {
        let session = server.accept().await?;
        let peer = session.remote_address();
        tracing::info!("client {peer} connected");
        match run_session(session, &cfg, &token, &fingerprint).await {
            Ok(()) => tracing::info!("client {peer} disconnected"),
            Err(e) => tracing::warn!("client {peer}: {e:#}"),
        }
    }
}

/// How long after the connection is gone the physical monitors may stay
/// off before the watchdog turns them back on.
const TEARDOWN_LIMIT: Duration = Duration::from_secs(3);

/// Pause between turning physical monitors off/on and adding/removing the
/// VR ones, so the desktop shell sees one change at a time.
const OUTPUT_SETTLE: Duration = Duration::from_millis(500);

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

/// Pairs a new device: a PIN on the desktop, typed in the headset; the
/// device gets its own token and the server's addresses.
async fn pair_device(
    ctl_tx: &mut ControlSender,
    ctl_rx: &mut ControlReceiver,
    device: &str,
    fingerprint: &headset_workspaces_transport::Fingerprint,
) -> Result<()> {
    const ATTEMPTS: u8 = 3;
    const VALID_FOR: Duration = Duration::from_secs(120);
    let device: String = device
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect();
    let pin = pairing::random_pin()?;
    let code = headset_workspaces_transport::fingerprint_code(fingerprint);
    let shown = format!("{} {}", &pin[..3], &pin[3..]);
    tracing::info!("pairing «{device}»: PIN {shown}, server code {code}");
    // Best effort: without a notification daemon the log has it.
    let _ = tokio::process::Command::new("notify-send")
        .args([
            "-u",
            "critical",
            "-a",
            "headset-workspaces",
            "-t",
            "120000",
            &format!("Сопряжение: {device}"),
            &format!("PIN: {shown}\nКод сервера: {code} — должен совпасть с кодом в шлеме"),
        ])
        .status()
        .await;
    ctl_tx
        .send(&Control::PairChallenge { attempts: ATTEMPTS })
        .await?;
    let deadline = tokio::time::Instant::now() + VALID_FOR;
    let mut left = ATTEMPTS;
    loop {
        let msg = match tokio::time::timeout_at(deadline, ctl_rx.recv()).await {
            Ok(m) => m?,
            Err(_) => return reject(ctl_tx, "PIN expired").await,
        };
        let Some(Control::PairPin { pin: given }) = msg else {
            bail!("pairing: expected a PIN, got {msg:?}");
        };
        if pairing::matches(&pin, given.trim()) {
            break;
        }
        left -= 1;
        tracing::info!("pairing «{device}»: wrong PIN, {left} attempt(s) left");
        if left == 0 {
            return reject(ctl_tx, "wrong PIN").await;
        }
        ctl_tx.send(&Control::PairRetry { attempts: left }).await?;
    }
    let mut devices = pairing::Devices::load();
    let token = devices.add(&device)?;
    devices.save()?;
    let addresses = tokio::task::spawn_blocking(pairing::host_addresses).await?;
    tracing::info!("paired «{device}»; addresses {addresses:?}");
    ctl_tx
        .send(&Control::Paired {
            name: pairing::host_name(),
            token,
            addresses,
        })
        .await?;
    ctl_tx.finish().await;
    Ok(())
}

async fn run_session(
    session: Session,
    cfg: &ServeConfig,
    token: &str,
    fingerprint: &headset_workspaces_transport::Fingerprint,
) -> Result<()> {
    let (media, mut ctl_tx, mut ctl_rx) = session.split();

    let caps = match tokio::time::timeout(Duration::from_secs(5), ctl_rx.recv()).await {
        Ok(Ok(Some(Control::Pair {
            protocol_version,
            device,
        }))) => {
            if protocol_version != PROTOCOL_VERSION {
                let reason =
                    format!("protocol {protocol_version}, server speaks {PROTOCOL_VERSION}");
                return reject(&mut ctl_tx, &reason).await;
            }
            return pair_device(&mut ctl_tx, &mut ctl_rx, &device, fingerprint).await;
        }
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
            if !pairing::token_accepted(token, &given) {
                return reject(&mut ctl_tx, "invalid pairing token").await;
            }
            tracing::info!("hello: {capabilities:?}");
            ctl_tx
                .send(&Control::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    server_time: now_us(),
                })
                .await?;
            capabilities
        }
        Ok(Ok(other)) => bail!("expected Hello, got {other:?}"),
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!("no Hello within 5 s"),
    };

    // Small queue per monitor: if the network can't keep up we'd rather
    // drop (→ IDR) than let latency pile up (TZ §6).
    let max = cfg.max_monitors.min(caps.max_monitors).max(1);
    // Economy mode: the client says what its link can take.
    let mut defaults = cfg.monitor.clone();
    if caps.max_kbps > 0 && caps.max_kbps < defaults.peak_kbps {
        defaults.peak_kbps = caps.max_kbps;
    }
    let max_refresh_mhz = (caps.max_refresh_mhz > 0).then_some(caps.max_refresh_mhz);
    if caps.max_kbps > 0 || max_refresh_mhz.is_some() {
        tracing::info!(
            "economy: peak {} kbps, refresh ≤ {} Hz",
            defaults.peak_kbps,
            max_refresh_mhz.map_or(0, |r| r / 1000)
        );
    }
    let (tx, rx) = mpsc::channel(2 * max as usize);
    let (layouts_tx, layouts) = mpsc::unbounded_channel();
    let mut monitors = tokio::task::block_in_place(|| {
        Monitors::new(defaults, max, max_refresh_mhz, tx, layouts_tx)
    })?;
    // Last session's monitors (VR-1 at least).
    tokio::task::block_in_place(|| monitors.restore())?;
    // Only once the VR monitors exist, so the desktop always has a monitor.
    let physical = if cfg.disable_physical {
        // One monitor change at a time: shells (Noctalia) were seen to
        // crash on a new output and a disabled one landing together.
        tokio::time::sleep(OUTPUT_SETTLE).await;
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
    // Workspaces back on the VR monitors they were on last time.
    if let Err(e) = tokio::task::block_in_place(|| monitors.restore_workspaces()) {
        tracing::warn!("restoring workspaces: {e:#}");
    }

    let frames = if caps.reliable_video {
        tracing::info!("video on a reliable stream");
        let out = media.open_reliable().await?;
        Frames::Reliable(AbortOnDrop(tokio::spawn(send_reliable(out, rx))))
    } else {
        Frames::Datagrams(rx)
    };
    // If the headset is gone but the teardown below hangs, the physical
    // monitors come back anyway: the user must never be left blind.
    let watchdog = physical.as_ref().map(|_| {
        let media = media.clone();
        AbortOnDrop(tokio::spawn(async move {
            let _ = media.closed().await;
            tokio::time::sleep(TEARDOWN_LIMIT).await;
            tokio::task::spawn_blocking(crate::cleanup::reenable_disabled_now).await?;
            Ok(())
        }))
    });
    let mut physical = physical;
    let result = stream(
        &media,
        &mut ctl_tx,
        &mut ctl_rx,
        &mut monitors,
        physical.as_mut(),
        frames,
        layouts,
    )
    .await;
    // Every exit path ends here (TZ §4.2): remember where the workspaces
    // are, physical monitors back on (and workspaces back) first, then the
    // VR monitors go — joining pipelines can take a frame, so off the
    // async threads.
    tokio::task::spawn_blocking(move || {
        if let Err(e) = monitors.record_workspaces() {
            tracing::warn!("saving workspace placement: {e:#}");
        }
        if physical.is_some() {
            drop(physical);
            drop(watchdog);
            std::thread::sleep(OUTPUT_SETTLE); // as above, one change at a time
        }
        drop(monitors);
    })
    .await?;
    result
}

/// Where encoded frames go.
enum Frames {
    /// Packetized into datagrams by the session loop (LAN).
    Datagrams(mpsc::Receiver<EncodedFrame>),
    /// Whole frames written by their own task; while the link is full it
    /// stops reading, the queue fills and the pipelines skip frames.
    Reliable(AbortOnDrop),
}

struct AbortOnDrop(tokio::task::JoinHandle<Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sent frames and bytes, logged every 5 s.
struct SendStats {
    frames: u64,
    bytes: u64,
    since: tokio::time::Instant,
}

impl SendStats {
    fn new() -> Self {
        Self {
            frames: 0,
            bytes: 0,
            since: tokio::time::Instant::now(),
        }
    }

    fn add(&mut self, bytes: usize, what: impl FnOnce() -> String) {
        self.frames += 1;
        self.bytes += bytes as u64;
        let secs = self.since.elapsed().as_secs_f64();
        if secs >= 5.0 {
            tracing::info!(
                "sent {:.1} fps, {:.2} Mbit/s, {}",
                self.frames as f64 / secs,
                self.bytes as f64 * 8.0 / secs / 1e6,
                what()
            );
            *self = Self::new();
        }
    }
}

async fn send_reliable(
    mut out: ReliableSender,
    mut rx: mpsc::Receiver<EncodedFrame>,
) -> Result<()> {
    let mut frame_ids: HashMap<MonitorId, u32> = HashMap::new();
    let mut stats = SendStats::new();
    while let Some(f) = rx.recv().await {
        let id = frame_ids.entry(f.monitor).or_insert(0);
        // One message per frame: nothing is lost, so no need to split.
        for m in packetize(f.monitor, *id, f.timestamp_us, f.key, &f.data, usize::MAX) {
            out.send(&m).await?;
        }
        *id = id.wrapping_add(1);
        stats.add(f.data.len(), || "reliable stream".into());
    }
    Ok(())
}

async fn stream(
    media: &MediaChannel,
    ctl_tx: &mut ControlSender,
    ctl_rx: &mut ControlReceiver,
    monitors: &mut Monitors,
    mut physical: Option<&mut PhysicalOff>,
    frames: Frames,
    mut layouts: mpsc::UnboundedReceiver<Started>,
) -> Result<()> {
    let mut frame_ids: HashMap<MonitorId, u32> = HashMap::new();
    let mut stats = SendStats::new();
    // Hyprland re-reads its config on its own (any save of a config file):
    // that turns the physical monitors back on and resets the VR monitors'
    // modes. Watched only while streaming, so the reloads our own teardown
    // does aren't seen.
    let (reload_tx, mut reloads) = mpsc::unbounded_channel();
    let _events = match tokio::task::block_in_place(|| {
        HyprlandBackend::connect()?.watch_events(move |ev| match ev {
            CompositorEvent::ConfigReloaded => reload_tx.send(()).is_ok(),
            _ => true,
        })
    }) {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::warn!("not watching Hyprland config reloads: {e:#}");
            None
        }
    };
    // The headset microphone, while the client has it on.
    let mut mic: Option<crate::mic::VirtualMic> = None;
    // Desktop sound to the headset, while the client has it on.
    let mut sound: Option<crate::sound::VirtualOutput> = None;
    // Typing from the headset keyboard (created on first use).
    let mut keyboard: Option<crate::vkbd::VirtualKeyboard> = None;
    let mut text_router = crate::textroute::TextRouter::default();
    // A physical keyboard on the headset (created on first key).
    let mut physical_keyboard: Option<crate::keyboard::PhysicalKeyboard> = None;
    // The controller ray as a mouse (created on first use).
    let mut pointer: Option<crate::vptr::VirtualPointer> = None;
    // Bitrate adapted to the link from the client's reports.
    let mut rate = crate::rate::RateController::new(monitors.defaults.peak_kbps);
    ctl_tx
        .send(&Control::RateLimit {
            kbps: rate.current(),
        })
        .await?;
    let (mut rx, mut writer) = match frames {
        Frames::Datagrams(rx) => (Some(rx), None),
        Frames::Reliable(w) => (None, Some(w)),
    };
    loop {
        tokio::select! {
            // Listed first: a new Layout must reach the client before frames
            // of the new size do.
            biased;
            started = layouts.recv() => {
                let Some(started) = started else { bail!("video pipelines stopped") };
                tracing::info!(
                    "VR-{} = {} {}x{} scale {} at {},{}",
                    started.id.0 + 1, started.output.0, started.width, started.height,
                    started.scale, started.position.x, started.position.y
                );
                match tokio::task::block_in_place(|| monitors.started(started)) {
                    Ok(true) => ctl_tx.send(&monitors.layout()).await?,
                    Ok(false) => {}
                    Err(e) => tracing::warn!("rearrange monitors: {e:#}"),
                }
            }
            Some(()) = reloads.recv() => {
                // Let the reload settle (and coalesce a burst of them).
                tokio::time::sleep(OUTPUT_SETTLE).await;
                while reloads.try_recv().is_ok() {}
                tracing::info!("Hyprland config reloaded: putting the monitors back");
                if let Some(p) = physical.as_deref_mut()
                    && let Err(e) = tokio::task::block_in_place(|| p.reapply())
                {
                    tracing::warn!("physical monitors off again: {e:#}");
                }
                if let Err(e) = tokio::task::block_in_place(|| monitors.reapply()) {
                    tracing::warn!("VR monitors back: {e:#}");
                }
            }
            r = async { (&mut writer.as_mut().expect("guarded").0).await }, if writer.is_some() => {
                r??;
                bail!("video pipelines stopped");
            }
            frame = async { rx.as_mut().expect("guarded").recv().await }, if rx.is_some() => {
                let Some(f) = frame else { bail!("video pipelines stopped") };
                let max = media.max_datagram();
                let id = frame_ids.entry(f.monitor).or_insert(0);
                for m in packetize(f.monitor, *id, f.timestamp_us, f.key, &f.data, max) {
                    media.send(&m)?;
                }
                *id = id.wrapping_add(1);
                stats.add(f.data.len(), || format!(
                    "{} monitors, rtt {:.1} ms",
                    monitors.count(),
                    media.rtt().as_secs_f64() * 1e3
                ));
            }
            msg = ctl_rx.recv() => match msg? {
                Some(Control::RecoveryRequest { monitor_id }) => monitors.request_idr(monitor_id),
                Some(Control::Pointer(ev)) => {
                    if pointer.is_none() {
                        match tokio::task::block_in_place(crate::vptr::VirtualPointer::start) {
                            Ok(p) => pointer = Some(p),
                            Err(e) => tracing::warn!("virtual pointer: {e:#}"),
                        }
                    }
                    if let Some(p) = &pointer {
                        use crate::vptr::Cmd;
                        match ev {
                            PointerEvent::Move { monitor, x, y } => {
                                if let Some(output) = monitors.output_name(monitor) {
                                    p.send(Cmd::Move(output, x, y));
                                }
                            }
                            PointerEvent::Relative { dx, dy } => p.send(Cmd::Relative(dx, dy)),
                            PointerEvent::Button { button, pressed } => p.send(Cmd::Button(button, pressed)),
                            PointerEvent::Scroll { pixels } => p.send(Cmd::Scroll(pixels)),
                        }
                    }
                }
                Some(Control::Key { code, pressed }) => {
                    if physical_keyboard.is_none() {
                        match tokio::task::block_in_place(crate::keyboard::PhysicalKeyboard::start) {
                            Ok(k) => physical_keyboard = Some(k),
                            Err(e) => tracing::warn!("keyboard: {e:#}"),
                        }
                    }
                    if let Some(k) = &physical_keyboard {
                        k.key(code, pressed);
                    }
                }
                Some(Control::Text(ops)) => {
                    text_router.route(ops, |presses| {
                        if keyboard.is_none() {
                            match tokio::task::block_in_place(crate::vkbd::VirtualKeyboard::start) {
                                Ok(k) => keyboard = Some(k),
                                Err(e) => tracing::warn!("virtual keyboard: {e:#}"),
                            }
                        }
                        if let Some(k) = &keyboard {
                            k.type_ops(presses);
                        }
                    });
                }
                Some(Control::Audio { on }) => {
                    if on && sound.is_none() {
                        match tokio::task::block_in_place(|| crate::sound::VirtualOutput::create(media.clone())) {
                            Ok(s) => sound = Some(s),
                            Err(e) => tracing::warn!("sound to the headset: {e:#}"),
                        }
                    } else if !on {
                        tokio::task::block_in_place(|| drop(sound.take()));
                    }
                }
                Some(Control::Mic { on }) => {
                    if on && mic.is_none() {
                        match tokio::task::block_in_place(crate::mic::VirtualMic::create) {
                            Ok(m) => mic = Some(m),
                            Err(e) => tracing::warn!("headset microphone: {e:#}"),
                        }
                    } else if !on {
                        tokio::task::block_in_place(|| drop(mic.take()));
                    }
                }
                Some(Control::Ping { seq, client_time }) => {
                    ctl_tx.send(&Control::Pong { seq, client_time, server_time: now_us() }).await?;
                }
                Some(Control::SetMode { monitor_id, width, height, refresh_mhz, scale_milli }) => {
                    let scale = scale_milli as f64 / 1000.0;
                    tracing::info!("client: VR-{} → {width}x{height}@{} scale {scale}", monitor_id.0 + 1, refresh_mhz / 1000);
                    let mode = Mode { width, height, refresh_mhz };
                    if let Err(e) = tokio::task::block_in_place(|| monitors.set_mode(monitor_id, mode, scale)) {
                        tracing::warn!("set mode: {e:#}");
                    }
                }
                Some(Control::AddMonitor { width, height, refresh_mhz, scale_milli }) => {
                    let mode = Mode { width, height, refresh_mhz };
                    match tokio::task::block_in_place(|| monitors.add(mode, scale_milli as f64 / 1000.0, None)) {
                        Ok(Some(id)) => tracing::info!("client: added VR-{}", id.0 + 1),
                        Ok(None) => tracing::info!("client: add refused, already {} monitors", monitors.count()),
                        Err(e) => tracing::warn!("add monitor: {e:#}"),
                    }
                }
                Some(Control::MoveMonitor { id, left }) => {
                    match tokio::task::block_in_place(|| monitors.move_slot(id, left)) {
                        Ok(true) => {
                            tracing::info!("client: VR-{} moved {}", id.0 + 1, if left { "left" } else { "right" });
                            ctl_tx.send(&monitors.layout()).await?;
                        }
                        Ok(false) => {}
                        Err(e) => tracing::warn!("move monitor: {e:#}"),
                    }
                }
                Some(Control::RemoveMonitor { id }) => {
                    match tokio::task::block_in_place(|| monitors.remove(id)) {
                        Ok(true) => {
                            tracing::info!("client: removed VR-{}", id.0 + 1);
                            ctl_tx.send(&monitors.layout()).await?;
                        }
                        Ok(false) => tracing::info!("client: VR-{} can't be removed", id.0 + 1),
                        Err(e) => tracing::warn!("remove monitor: {e:#}"),
                    }
                }
                Some(other) => tracing::debug!("ignoring {other:?}"),
                None => return Ok(()),
            },
            m = media.recv() => match m? {
                Media::Mic(p) => {
                    if let Some(mic) = mic.as_mut() {
                        mic.push(&p);
                    }
                }
                Media::Stats(s) => {
                    tracing::debug!(
                        "link: {} frames, loss {:.1} %, queue {} ms, rtt {} ms",
                        s.frames,
                        s.loss_ppm as f32 / 10_000.0,
                        s.queue_delay_us / 1000,
                        s.rtt_us / 1000
                    );
                    if let Some(kbps) = rate.on_stats(&s, std::time::Instant::now()) {
                        tracing::info!(
                            "bitrate ceiling {kbps} kbps (loss {:.1} %, queue {} ms)",
                            s.loss_ppm as f32 / 10_000.0,
                            s.queue_delay_us / 1000
                        );
                        monitors.set_peak_kbps(kbps);
                        ctl_tx.send(&Control::RateLimit { kbps }).await?;
                    }
                }
                _ => {}
            },
            r = media.closed() => return r,
        }
    }
}

/// The session's VR monitors (TZ §4.2.1). Slot ids are stable; in the
/// compositor layout they sit left to right in the same order as the arc in
/// the headset: … VR-5, VR-3, VR-1, VR-2, VR-4 …, flush with each other,
/// right of the physical monitors.
struct Monitors {
    defaults: MonitorDefaults,
    max: u8,
    /// Client's refresh ceiling (economy mode). Slots keep the mode asked
    /// for, so it is remembered; only the compositor and encoder get less.
    max_refresh_mhz: Option<u32>,
    /// Left edge of the VR group (right edge of the physical monitors).
    base_x: i32,
    slots: BTreeMap<MonitorId, Slot>,
    frames: mpsc::Sender<EncodedFrame>,
    layouts: mpsc::UnboundedSender<Started>,
    /// Moves neighbours synchronously, in an order that never overlaps
    /// (Hyprland warns about overlapping monitors even for a moment).
    backend: HyprlandBackend,
    /// Moves to apply once a shrinking monitor has actually shrunk.
    deferred: Option<(MonitorId, BTreeMap<MonitorId, Position>)>,
    /// Monitors and workspace placement remembered between sessions.
    state: State,
    /// Slots left to right (may hold slots not present now).
    order: Vec<MonitorId>,
}

struct Slot {
    pipeline: Pipeline,
    mode: Mode,
    scale: f64,
    position: Position,
    /// Latest report from the pipeline; `None` until it streams.
    started: Option<Started>,
}

impl Monitors {
    fn new(
        defaults: MonitorDefaults,
        max: u8,
        max_refresh_mhz: Option<u32>,
        frames: mpsc::Sender<EncodedFrame>,
        layouts: mpsc::UnboundedSender<Started>,
    ) -> Result<Self> {
        let backend = HyprlandBackend::connect()?;
        let base_x = backend
            .outputs()?
            .iter()
            .filter(|o| o.enabled && !o.virtual_output)
            .map(|o| o.position.x + o.logical_size().0)
            .max()
            .unwrap_or(0);
        Ok(Self {
            defaults,
            max,
            max_refresh_mhz,
            base_x,
            slots: BTreeMap::new(),
            frames,
            layouts,
            backend,
            deferred: None,
            order: Vec::new(),
            state: State::load(),
        })
    }

    /// The mode as actually run: within the client's refresh ceiling.
    fn effective(&self, mode: Mode) -> Mode {
        Mode {
            refresh_mhz: self
                .max_refresh_mhz
                .map_or(mode.refresh_mhz, |m| mode.refresh_mhz.min(m)),
            ..mode
        }
    }

    /// The compositor output of a VR monitor.
    /// New bitrate ceiling for every monitor (and those added later).
    fn set_peak_kbps(&mut self, kbps: u32) {
        self.defaults.peak_kbps = kbps;
        for s in self.slots.values() {
            s.pipeline.set_peak_kbps(kbps);
        }
    }

    fn output_name(&self, id: MonitorId) -> Option<String> {
        self.slots.get(&id).map(|s| s.pipeline.output().0.clone())
    }

    fn count(&self) -> usize {
        self.slots.len()
    }

    /// Left-to-right rank of a slot: VR-1 in the middle, then alternately
    /// right (VR-2, VR-4, …) and left (VR-3, VR-5, …).
    fn rank(id: MonitorId) -> i32 {
        let k = id.0 as i32;
        if k % 2 == 1 { (k + 1) / 2 } else { -k / 2 }
    }

    fn logical_width(mode: Mode, scale: f64) -> i32 {
        (mode.width as f64 / scale).round() as i32
    }

    /// Puts `id` into the left-to-right order if it isn't there: where its
    /// default rank falls among the others (VR-1 middle, odd right, even
    /// left), so the default arc stays as it was.
    fn place_in_order(&mut self, id: MonitorId) {
        if self.order.contains(&id) {
            return;
        }
        let at = self
            .order
            .iter()
            .position(|o| Self::rank(*o) > Self::rank(id))
            .unwrap_or(self.order.len());
        self.order.insert(at, id);
    }

    fn order_of(&self, id: MonitorId) -> usize {
        self.order
            .iter()
            .position(|o| *o == id)
            .unwrap_or(usize::MAX)
    }

    /// Positions for a set of (slot, mode, scale): flush, left to right in
    /// the user's order.
    fn arrange(&self, members: &[(MonitorId, Mode, f64)]) -> BTreeMap<MonitorId, Position> {
        let mut sorted = members.to_vec();
        sorted.sort_by_key(|(id, ..)| (self.order_of(*id), Self::rank(*id)));
        let mut x = self.base_x;
        let mut out = BTreeMap::new();
        for (id, mode, scale) in sorted {
            out.insert(id, Position { x, y: 0 });
            x += Self::logical_width(mode, scale);
        }
        out
    }

    fn members(&self) -> Vec<(MonitorId, Mode, f64)> {
        self.slots
            .iter()
            .map(|(&id, s)| (id, s.mode, s.scale))
            .collect()
    }

    /// Moves the slots (except `except`) to their place in `target`, now:
    /// rightward moves rightmost-first, then leftward moves leftmost-first,
    /// so a monitor only ever moves into free space. A position-only change
    /// doesn't disturb capture (checked live), so no pipeline restart.
    /// Blocking (IPC).
    fn move_now(
        &mut self,
        target: &BTreeMap<MonitorId, Position>,
        except: Option<MonitorId>,
    ) -> Result<()> {
        let mut moves: Vec<(MonitorId, i32, Position)> = self
            .slots
            .iter()
            .filter(|(id, _)| Some(**id) != except)
            .filter_map(|(&id, s)| {
                target
                    .get(&id)
                    .filter(|p| **p != s.position)
                    .map(|&p| (id, s.position.x, p))
            })
            .collect();
        let (mut right, mut left): (Vec<_>, Vec<_>) =
            moves.drain(..).partition(|(_, old, new)| new.x > *old);
        right.sort_by_key(|(_, old, _)| -old);
        left.sort_by_key(|(_, old, _)| *old);
        for (id, _, pos) in right.into_iter().chain(left) {
            let mode = self.effective(self.slots[&id].mode);
            let slot = self.slots.get_mut(&id).expect("present");
            self.backend
                .configure_output(slot.pipeline.output(), mode, pos, slot.scale)?;
            if let Some(st) = slot.started.as_mut() {
                st.position = pos;
            }
            slot.position = pos;
        }
        Ok(())
    }

    /// Adds `slot` (or the lowest free one); `None` at the limit or if the
    /// slot is taken. Blocking.
    fn add(
        &mut self,
        mode: Mode,
        scale: f64,
        slot: Option<MonitorId>,
    ) -> Result<Option<MonitorId>> {
        let free = (0..self.max)
            .map(MonitorId)
            .find(|id| !self.slots.contains_key(id));
        let id = match slot {
            Some(s) if s.0 < self.max && !self.slots.contains_key(&s) => s,
            Some(_) => return Ok(None),
            None => match free {
                Some(id) => id,
                None => return Ok(None),
            },
        };
        self.place_in_order(id);
        let mut members = self.members();
        members.push((id, mode, scale));
        let target = self.arrange(&members);
        // Make room first (e.g. VR-3 goes left of VR-1, which shifts right),
        // then create the new monitor in the freed space.
        self.move_now(&target, None)?;
        let cfg = PipelineConfig {
            id,
            position: target[&id],
            mode: self.effective(mode),
            scale,
            peak_kbps: self.defaults.peak_kbps,
            quality: self.defaults.quality,
        };
        let pipeline = Pipeline::start(cfg, self.frames.clone(), self.layouts.clone())?;
        self.slots.insert(
            id,
            Slot {
                pipeline,
                mode,
                scale,
                position: target[&id],
                started: None,
            },
        );
        self.save_monitors();
        Ok(Some(id))
    }

    /// Removes a slot (never VR-1); its workspaces move to the others.
    /// Returns false if it can't be removed. Blocking.
    fn remove(&mut self, id: MonitorId) -> Result<bool> {
        if id == MonitorId(0) {
            return Ok(false);
        }
        let Some(slot) = self.slots.remove(&id) else {
            return Ok(false);
        };
        drop(slot.pipeline); // stops capture, removes the output
        let target = self.arrange(&self.members());
        self.move_now(&target, None)?;
        self.save_monitors();
        Ok(true)
    }

    /// Changes a slot's mode in place. Growing: neighbours make room first.
    /// Shrinking: they close the gap once it has actually shrunk (`started`).
    fn set_mode(&mut self, id: MonitorId, mut mode: Mode, scale: f64) -> Result<()> {
        let Some(slot) = self.slots.get(&id) else {
            bail!("no VR-{}", id.0 + 1)
        };
        // The client echoes the refresh from the layout, which is capped in
        // economy mode: keep remembering the uncapped one.
        if mode.refresh_mhz == self.effective(slot.mode).refresh_mhz {
            mode.refresh_mhz = slot.mode.refresh_mhz;
        }
        let grows = Self::logical_width(mode, scale) > Self::logical_width(slot.mode, slot.scale);
        let mut members = self.members();
        if let Some(m) = members.iter_mut().find(|m| m.0 == id) {
            (m.1, m.2) = (mode, scale);
        }
        let target = self.arrange(&members);
        if grows {
            self.move_now(&target, Some(id))?;
        } else {
            self.deferred = Some((id, target.clone()));
        }
        let slot = self.slots.get_mut(&id).expect("present");
        (slot.mode, slot.scale, slot.position) = (mode, scale, target[&id]);
        let effective = self.effective(mode);
        let slot = self.slots.get_mut(&id).expect("present");
        slot.pipeline
            .request_reconfigure(effective, scale, slot.position);
        self.save_monitors();
        Ok(())
    }

    /// Creates the monitors of the last session (VR-1 at least), on the
    /// same slots and in the same modes. Blocking.
    fn restore(&mut self) -> Result<()> {
        // The user's left-to-right order, as last arranged.
        self.order = self
            .state
            .order
            .iter()
            .filter(|&&s| s < self.max)
            .map(|&s| MonitorId(s))
            .collect();
        let mut saved = self.state.monitors.clone();
        saved.retain(|m| m.slot < self.max);
        saved.sort_by_key(|m| m.slot);
        if saved.first().is_none_or(|m| m.slot != 0) {
            let d = &self.defaults;
            let vr1 = SavedMonitor {
                slot: 0,
                width: d.mode.width,
                height: d.mode.height,
                refresh_mhz: d.mode.refresh_mhz,
                scale: d.scale,
            };
            saved.insert(0, vr1);
        }
        for m in saved {
            let mode = Mode {
                width: m.width,
                height: m.height,
                refresh_mhz: m.refresh_mhz,
            };
            match self.add(mode, m.scale, Some(MonitorId(m.slot))) {
                Ok(_) => {}
                // VR-1 is required; the others are best effort.
                Err(e) if m.slot == 0 => return Err(e),
                Err(e) => tracing::warn!("restoring VR-{}: {e:#}", m.slot + 1),
            }
        }
        Ok(())
    }

    /// After a config reload: VR monitors whose mode, scale or position it
    /// reset go back to what the session has (the pipeline restarts capture
    /// at the right size and reports a new layout). Blocking.
    fn reapply(&mut self) -> Result<()> {
        let outputs = self.backend.outputs()?;
        for (id, slot) in &self.slots {
            let mode = self.effective(slot.mode);
            let Some(o) = outputs.iter().find(|o| o.name == *slot.pipeline.output()) else {
                continue;
            };
            let same = o.mode.width == mode.width
                && o.mode.height == mode.height
                && o.mode.refresh_mhz.abs_diff(mode.refresh_mhz) < 1000
                && (o.scale - slot.scale).abs() < 0.01
                && o.position == slot.position;
            if !same {
                tracing::info!(
                    "VR-{}: {}x{} → back to {}x{}",
                    id.0 + 1,
                    o.mode.width,
                    o.mode.height,
                    mode.width,
                    mode.height
                );
                slot.pipeline
                    .request_reconfigure(mode, slot.scale, slot.position);
            }
        }
        Ok(())
    }

    /// Moves a slot one place left / right among the present monitors.
    /// Returns false at the edge. Blocking.
    fn move_slot(&mut self, id: MonitorId, left: bool) -> Result<bool> {
        if !self.slots.contains_key(&id) {
            return Ok(false);
        }
        let mut present: Vec<MonitorId> = self.slots.keys().copied().collect();
        present.sort_by_key(|p| (self.order_of(*p), Self::rank(*p)));
        let i = present.iter().position(|p| *p == id).expect("present");
        let j = match (left, i) {
            (true, 0) => return Ok(false),
            (true, i) => i - 1,
            (false, i) if i + 1 == present.len() => return Ok(false),
            (false, i) => i + 1,
        };
        let neighbour = present[j];
        let (a, b) = (self.order_of(id), self.order_of(neighbour));
        self.order.swap(a, b);
        let target = self.arrange(&self.members());
        // Park the mover beyond everything first: then every move goes into
        // free space (Hyprland warns about overlapping monitors otherwise).
        let far = self
            .slots
            .values()
            .map(|s| s.position.x + Self::logical_width(s.mode, s.scale))
            .max()
            .unwrap_or(self.base_x)
            + 1000;
        let park = Position { x: far, y: 0 };
        let mode = self.effective(self.slots[&id].mode);
        let slot = self.slots.get_mut(&id).expect("present");
        self.backend
            .configure_output(slot.pipeline.output(), mode, park, slot.scale)?;
        slot.position = park;
        self.move_now(&target, None)?;
        self.save_monitors();
        Ok(true)
    }

    fn save_monitors(&mut self) {
        self.state.order = self.order.iter().map(|id| id.0).collect();
        self.state.monitors = self
            .slots
            .iter()
            .map(|(id, s)| SavedMonitor {
                slot: id.0,
                width: s.mode.width,
                height: s.mode.height,
                refresh_mhz: s.mode.refresh_mhz,
                scale: s.scale,
            })
            .collect();
        if let Err(e) = self.state.save() {
            tracing::warn!("saving state: {e:#}");
        }
    }

    /// Puts workspaces back on the VR monitors they were on last session
    /// (those that exist: Hyprland drops empty workspaces). Blocking.
    fn restore_workspaces(&mut self) -> Result<()> {
        let now: HashMap<i64, String> = self
            .backend
            .workspaces()?
            .into_iter()
            .map(|w| (w.id.0, w.output.0))
            .collect();
        for (&ws, &slot) in &self.state.workspaces {
            let (Some(current), Some(s)) = (now.get(&ws), self.slots.get(&MonitorId(slot))) else {
                continue;
            };
            let target = s.pipeline.output();
            if *current != target.0 {
                self.backend.move_workspace(WorkspaceId(ws), target)?;
                tracing::info!("workspace {ws} → VR-{}", slot + 1);
            }
        }
        Ok(())
    }

    /// Remembers which workspace is on which VR monitor (session end,
    /// before they move back to the physical monitors). Blocking.
    fn record_workspaces(&mut self) -> Result<()> {
        let slot_of: HashMap<String, u8> = self
            .slots
            .iter()
            .map(|(id, s)| (s.pipeline.output().0.clone(), id.0))
            .collect();
        let placement: BTreeMap<_, _> = self
            .backend
            .workspaces()?
            .into_iter()
            .filter_map(|w| Some((w.id.0, *slot_of.get(&w.output.0)?)))
            .collect();
        // A live VR monitor always shows a workspace: nothing found means the
        // outputs are already gone (connection lost first), so keep what
        // was saved instead of forgetting it.
        if placement.is_empty() {
            tracing::debug!("VR monitors already gone: workspace placement kept");
            return Ok(());
        }
        self.state.workspaces = placement;
        tracing::info!("workspaces on VR monitors: {:?}", self.state.workspaces);
        self.state.save()
    }

    fn request_idr(&self, id: MonitorId) {
        if let Some(slot) = self.slots.get(&id) {
            slot.pipeline.request_idr();
        }
    }

    /// Records a pipeline report; true if the layout should be re-sent.
    fn started(&mut self, mut s: Started) -> Result<bool> {
        let id = s.id;
        let Some(slot) = self.slots.get_mut(&id) else {
            return Ok(false);
        }; // removed meanwhile
        // The session moves monitors, so it knows where they are: a report
        // can carry a position from before a neighbour pushed it aside.
        s.position = slot.position;
        slot.started = Some(s);
        if self.deferred.as_ref().is_some_and(|(d, _)| *d == id) {
            let (_, target) = self.deferred.take().expect("checked");
            self.move_now(&target, Some(id))?;
        }
        Ok(true)
    }

    /// All streaming monitors, by slot.
    fn layout(&self) -> Control {
        Control::Layout {
            monitors: self
                .slots
                .values()
                .filter_map(|slot| slot.started.as_ref())
                .map(|s| MonitorInfo {
                    id: s.id,
                    name: format!("VR-{}", s.id.0 + 1),
                    width: s.width,
                    height: s.height,
                    refresh_mhz: s.refresh_mhz,
                    scale_milli: (s.scale * 1000.0).round() as u32,
                    x: s.position.x,
                    y: s.position.y,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_puts_vr1_in_the_middle() {
        let mut ids: Vec<MonitorId> = (0..5).map(MonitorId).collect();
        ids.sort_by_key(|&id| Monitors::rank(id));
        // left to right: VR-5, VR-3, VR-1, VR-2, VR-4
        assert_eq!(
            ids,
            vec![
                MonitorId(4),
                MonitorId(2),
                MonitorId(0),
                MonitorId(1),
                MonitorId(3)
            ]
        );
    }
}
