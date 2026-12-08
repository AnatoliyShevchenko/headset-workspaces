//! Network → MediaCodec → the quad layer's Surface (TZ §7.2). Decoded
//! frames go straight to the system compositor; we never touch pixels.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::{Economy, EconomyMode, Server};
use headset_workspaces_protocol::video::Frame;
use headset_workspaces_protocol::{Capabilities, Codec, Control, MonitorId, MonitorInfo};
use headset_workspaces_transport::client::{
    ClientConfig, Delivery, LinkStats, resolve, run_client,
};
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

/// "Auto" economy gives the plain stream this long to deliver a frame.
const STARVED_AFTER: Duration = Duration::from_secs(6);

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
    /// Which server / route to use and how that's going (control panel).
    link: Arc<Link>,
    /// Microphone chunks to send (see `crate::mic`).
    mic_tx: UnboundedSender<Vec<u8>>,
    /// The microphone is on (re-announced to the server on every session).
    mic_on: Arc<AtomicBool>,
    /// Desktop sound wanted (re-announced likewise); where it goes.
    sound_on: Arc<AtomicBool>,
    jitter: Arc<Mutex<crate::speaker::Jitter>>,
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
    pub fn start(
        servers: Vec<Server>,
        economy: Economy,
        target: Target,
        dir: std::path::PathBuf,
    ) -> Result<Self> {
        let pins = crate::config::load_pins(&dir);
        let link = Arc::new(Link {
            servers: Mutex::new(servers),
            economy,
            pins: Mutex::new(pins),
            dir,
            text_focus: Arc::default(),
            state: Mutex::new(LinkState {
                target,
                generation: 0,
                status: Status::default(),
            }),
            stats: Arc::default(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let routes: Routes = Arc::default();
        let (layout_tx, layout) = sync_channel::<Vec<MonitorInfo>>(8);
        let (commands, outgoing) = unbounded_channel();
        let active = Arc::new(AtomicBool::new(false));
        let slow = Arc::new(AtomicBool::new(false));
        let (mic_tx, mic_rx) = unbounded_channel();
        let mic_on = Arc::new(AtomicBool::new(false));
        let sound_on = Arc::new(AtomicBool::new(false));
        let jitter: Arc<Mutex<crate::speaker::Jitter>> = Arc::default();
        let network = {
            let (stop, routes) = (stop.clone(), routes.clone());
            let (active, slow, link) = (active.clone(), slow.clone(), link.clone());
            let net = Net {
                outgoing,
                commands: commands.clone(),
                mic: mic_rx,
                mic_on: mic_on.clone(),
                sound_on: sound_on.clone(),
                jitter: jitter.clone(),
            };
            std::thread::Builder::new()
                .name("network".into())
                .spawn(move || network_loop(&link, routes, layout_tx, net, &stop, &active, &slow))?
        };
        Ok(Self {
            stop,
            active,
            slow,
            link,
            mic_tx,
            mic_on,
            sound_on,
            jitter,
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

    /// Forgets the trusted certificate of the current server (it changed
    /// and the user trusts the new one) and reconnects.
    pub fn trust_new_certificate(&self) {
        let name = {
            let st = self.link.lock();
            self.link.server(st.target.server).map(|s| s.name)
        };
        if let Some(name) = name {
            let mut pins = self.link.pins.lock().unwrap_or_else(|e| e.into_inner());
            pins.remove(&name);
            if let Err(e) = crate::config::save_pins(&self.link.dir, &pins) {
                warn!("saving pins: {e:#}");
            }
            info!("{name}: forgot the trusted certificate");
        }
        let mut st = self.link.lock();
        st.status.cert_changed = None;
        st.generation += 1;
    }

    /// A text field on the desktop got (true) or lost (false) focus since
    /// the last call.
    pub fn take_text_focus(&self) -> Option<bool> {
        self.link
            .text_focus
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub fn servers(&self) -> Vec<Server> {
        self.link
            .servers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Adds (or replaces, by name) a server just paired, trusts its
    /// certificate and saves both; returns its index.
    pub fn add_server(
        &self,
        server: Server,
        fingerprint: headset_workspaces_transport::Fingerprint,
    ) -> usize {
        let name = server.name.clone();
        let index = {
            let mut servers = self.link.servers.lock().unwrap_or_else(|e| e.into_inner());
            let i = match servers.iter().position(|s| s.name == name) {
                Some(i) => {
                    servers[i] = server;
                    i
                }
                None => {
                    servers.push(server);
                    servers.len() - 1
                }
            };
            if let Err(e) = crate::config::save_paired(&self.link.dir, &servers) {
                warn!("saving paired servers: {e:#}");
            }
            i
        };
        let mut pins = self.link.pins.lock().unwrap_or_else(|e| e.into_inner());
        pins.insert(name.clone(), fingerprint);
        if let Err(e) = crate::config::save_pins(&self.link.dir, &pins) {
            warn!("saving pins: {e:#}");
        }
        info!("paired with {name}");
        index
    }

    pub fn target(&self) -> Target {
        self.link.lock().target.clone()
    }

    /// Switches server / route / economy (reconnects) or (dis)connects.
    pub fn set_target(&self, target: Target) {
        let mut st = self.link.lock();
        if st.target != target {
            info!("link target {target:?}");
            st.target = target;
            st.generation += 1;
        }
    }

    /// Where the microphone puts its chunks.
    pub fn mic_sender(&self) -> UnboundedSender<Vec<u8>> {
        self.mic_tx.clone()
    }

    /// Tells the server to create / remove its virtual microphone.
    pub fn set_mic(&self, on: bool) {
        self.mic_on.store(on, Ordering::SeqCst);
        let _ = self.commands.send(Control::Mic { on });
    }

    /// A key of a keyboard on the headset (Linux key code).
    pub fn send_key(&self, code: u32, pressed: bool) {
        let _ = self.commands.send(Control::Key { code, pressed });
    }

    /// The controller ray as a mouse.
    pub fn send_pointer(&self, ev: headset_workspaces_protocol::PointerEvent) {
        let _ = self.commands.send(Control::Pointer(ev));
    }

    /// Text from the headset keyboard, to type on the desktop.
    pub fn send_text(&self, ops: Vec<headset_workspaces_protocol::TextOp>) {
        let _ = self.commands.send(Control::Text(ops));
    }

    /// Asks the server for the desktop sound (or stops it).
    pub fn set_sound(&self, on: bool) {
        self.sound_on.store(on, Ordering::SeqCst);
        let _ = self.commands.send(Control::Audio { on });
    }

    /// Where the desktop sound arrives (for the speaker).
    pub fn jitter(&self) -> Arc<Mutex<crate::speaker::Jitter>> {
        self.jitter.clone()
    }

    pub fn status(&self) -> Status {
        let mut status = self.link.lock().status.clone();
        if status.connected {
            status.stats = *self.link.stats.lock().unwrap_or_else(|e| e.into_inner());
        }
        status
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

    pub fn move_monitor(&self, id: MonitorId, left: bool) {
        let _ = self.commands.send(Control::MoveMonitor { id, left });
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

/// What the network thread receives from the app.
struct Net {
    outgoing: UnboundedReceiver<Control>,
    /// The sending end of `outgoing`, to queue the microphone state.
    commands: UnboundedSender<Control>,
    mic: UnboundedReceiver<Vec<u8>>,
    mic_on: Arc<AtomicBool>,
    sound_on: Arc<AtomicBool>,
    jitter: Arc<Mutex<crate::speaker::Jitter>>,
}

fn network_loop(
    link: &Link,
    routes: Routes,
    layout_tx: SyncSender<Vec<MonitorInfo>>,
    net: Net,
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
    let Net {
        mut outgoing,
        commands,
        mut mic,
        mic_on,
        sound_on,
        jitter,
    } = net;
    // With automatic routing: which address to try next — back to the first
    // after a session that ended normally, on to the next after a failure.
    let mut next = 0usize;
    // "Auto" economy found the plain stream unusable on this route (no
    // frame got through): (target generation, address index).
    let mut forced_economy: Option<(u64, usize)> = None;
    while !stop.load(Ordering::SeqCst) {
        let (target, generation) = {
            let st = link.lock();
            (st.target.clone(), st.generation)
        };
        let Some(server) = link
            .server(target.server)
            .filter(|_| target.connect && active.load(Ordering::SeqCst))
        else {
            link.set_status(|s| {
                s.connected = false;
                s.address = None;
            });
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        // Commands from before a disconnect (e.g. a mode switch) are stale;
        // the microphone state is not.
        while outgoing.try_recv().is_ok() {}
        if mic_on.load(Ordering::SeqCst) {
            let _ = commands.send(Control::Mic { on: true });
        }
        if sound_on.load(Ordering::SeqCst) {
            let _ = commands.send(Control::Audio { on: true });
        }
        jitter.lock().unwrap_or_else(|e| e.into_inner()).reset();
        let n = server.addresses.len().max(1);
        let index = target.route.unwrap_or(next) % n;
        let address = server.addresses[index].clone();
        let economy = Economy {
            mode: target.economy,
            ..link.economy
        };
        // Leave the session as soon as the target changes or we're hidden.
        let changed = || {
            stop.load(Ordering::SeqCst)
                || !active.load(Ordering::SeqCst)
                || link.lock().generation != generation
        };
        link.set_status(|s| {
            s.address = Some(index);
            s.connected = false;
        });
        let mut pin_used = headset_workspaces_transport::Pin::default();
        let starved = std::cell::RefCell::new(false);
        let result = (|| -> Result<()> {
            let ip = resolve(&address)?;
            let forced = forced_economy == Some((generation, index));
            let economy_on =
                economy.applies_to(ip.ip()) || (economy.mode == EconomyMode::Auto && forced);
            slow.store(economy_on, Ordering::Relaxed);
            link.set_status(|s| s.economy = economy_on);
            if economy_on {
                info!(
                    "{address}: economy mode ({} kbps, {} fps)",
                    economy.kbps, economy.fps
                );
            }
            *link.stats.lock().unwrap_or_else(|e| e.into_inner()) = LinkStats::default();
            let pin = headset_workspaces_transport::Pin {
                expected: link
                    .pins
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&server.name)
                    .copied(),
                ..Default::default()
            };
            pin_used = pin.clone();
            let client = ClientConfig {
                server: ip,
                token: server.token.clone(),
                capabilities: Capabilities {
                    decoders: vec![Codec::Hevc],
                    max_monitors: MAX_MONITORS,
                    audio: false,
                    mic: false,
                    max_kbps: if economy_on { economy.kbps } else { 0 },
                    max_refresh_mhz: if economy_on { economy.fps * 1000 } else { 0 },
                    reliable_video: economy_on,
                },
                stats: Some(link.stats.clone()),
                pin: pin.clone(),
                text_focus: Some(link.text_focus.clone()),
            };
            let on_layout = |monitors: &[MonitorInfo]| {
                // The first Layout comes right after the handshake.
                link.set_status(|s| {
                    s.connected = true;
                    s.error = None;
                    s.cert_changed = None;
                });
                // Trust on first use: remember this server's certificate.
                if pin.expected.is_none()
                    && let Some(fp) = pin.seen()
                {
                    let mut pins = link.pins.lock().unwrap_or_else(|e| e.into_inner());
                    if !pins.contains_key(&server.name) {
                        pins.insert(server.name.clone(), fp);
                        if let Err(e) = crate::config::save_pins(&link.dir, &pins) {
                            warn!("saving pins: {e:#}");
                        }
                        info!(
                            "{}: trusting certificate {}",
                            server.name,
                            headset_workspaces_transport::fingerprint_hex(&fp)
                        );
                    }
                }
                let _ = layout_tx.try_send(monitors.to_vec());
            };
            let session = run_client(
                client,
                &mut outgoing,
                Some(&mut mic),
                |a| jitter.lock().unwrap_or_else(|e| e.into_inner()).push(&a),
                on_layout,
                |id, f| {
                    if changed() {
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
                    if economy_on {
                        return match tx.send(f) {
                            Ok(()) => Delivery::Accepted,
                            Err(_) => Delivery::Busy,
                        };
                    }
                    match tx.try_send(f) {
                        Ok(()) => Delivery::Accepted,
                        Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                            Delivery::Busy
                        }
                    }
                },
            );
            // Also while connecting or without frames (dropping the session
            // closes the connection).
            // Auto economy: if the plain stream delivers nothing for a few
            // seconds (keyframes never get through a lossy, relayed or
            // congested path), reconnect with the economy stream.
            let auto_plain = economy.mode == EconomyMode::Auto && !economy_on;
            let started = Instant::now();
            rt.block_on(async {
                tokio::select! {
                    r = session => r,
                    () = async {
                        while !changed() {
                            if auto_plain
                                && started.elapsed() >= STARVED_AFTER
                                && link.lock().status.connected
                                && link.stats.lock().unwrap_or_else(|e| e.into_inner()).fps == 0.0
                            {
                                warn!("{address}: no frames get through, switching to the economy stream");
                                *starved.borrow_mut() = true;
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    } => Ok(()),
                }
            })
        })();
        let retargeted = link.lock().generation != generation;
        if std::mem::take(&mut *starved.borrow_mut()) {
            forced_economy = Some((generation, index));
            continue; // right away, same route
        }
        // Forced only for this session: the next one tries plain first
        // again (the link may have recovered, e.g. back on the home LAN).
        forced_economy = None;
        match result {
            Ok(()) => {
                info!("session with {address} ended");
                next = 0;
            }
            Err(e) => {
                warn!("{address}: {e:#}");
                let changed = pin_used
                    .mismatch()
                    .map(|fp| headset_workspaces_transport::fingerprint_hex(&fp));
                link.set_status(|s| {
                    s.error = Some(format!("{e:#}"));
                    s.cert_changed = changed.clone();
                });
                // Another route reaches the same server (and certificate):
                // only move on for network failures.
                if changed.is_none() {
                    next = index + 1;
                }
            }
        }
        link.set_status(|s| s.connected = false);
        if retargeted {
            next = 0;
        } else if !stop.load(Ordering::SeqCst) && active.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(1)); // then reconnect
        }
    }
}

/// Which server to stream from, chosen on the control panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Index into the configured servers.
    pub server: usize,
    /// Index into its addresses; `None` = try them in order.
    pub route: Option<usize>,
    pub economy: EconomyMode,
    /// False: stay disconnected.
    pub connect: bool,
}

/// How the link is doing, for the control panel.
#[derive(Debug, Clone, Default)]
pub struct Status {
    /// Session established (a `Layout` arrived).
    pub connected: bool,
    /// Address (index) in use or being tried.
    pub address: Option<usize>,
    /// Economy stream on this session.
    pub economy: bool,
    /// Last failure, until a session succeeds.
    pub error: Option<String>,
    /// The server showed another certificate than the trusted one (its
    /// fingerprint): not connecting until the user trusts it.
    pub cert_changed: Option<String>,
    pub stats: LinkStats,
}

struct LinkState {
    target: Target,
    /// Bumped on every target change: the session in progress ends.
    generation: u64,
    status: Status,
}

struct Link {
    /// Configured and paired servers (pairing adds to it).
    servers: Mutex<Vec<Server>>,
    /// Bitrate / fps ceilings of the economy stream.
    economy: Economy,
    /// Trusted server certificates by server name; where they are saved.
    pins: Mutex<crate::config::Pins>,
    dir: std::path::PathBuf,
    /// Latest text focus report from the server, taken by the app.
    text_focus: Arc<Mutex<Option<bool>>>,
    state: Mutex<LinkState>,
    stats: Arc<Mutex<LinkStats>>,
}

impl Link {
    fn server(&self, i: usize) -> Option<Server> {
        self.servers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(i)
            .cloned()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LinkState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_status(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.lock().status);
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
