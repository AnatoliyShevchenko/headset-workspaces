//! Network server: one client at a time, up to `max_monitors` VR monitors
//! (TZ §4.2.1 slots VR-1…VR-N).

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Result, bail};
use headset_workspaces_protocol::video::packetize;
use headset_workspaces_protocol::{Control, MonitorId, MonitorInfo, PROTOCOL_VERSION};
use headset_workspaces_transport::{ControlReceiver, ControlSender, MediaChannel, Server, Session};
use tokio::sync::mpsc;

use crate::backend::{CompositorBackend, Mode, Position, hyprland::HyprlandBackend};
use crate::capture::monotonic_now;
use crate::pairing;
use crate::physical::PhysicalOff;
use crate::pipeline::{EncodedFrame, Pipeline, PipelineConfig, Started};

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
    let server = Server::bind(listen)?;
    tracing::info!("listening on {} (QUIC/UDP)", server.local_addr()?);
    loop {
        let session = server.accept().await?;
        let peer = session.remote_address();
        tracing::info!("client {peer} connected");
        match run_session(session, &cfg, &token).await {
            Ok(()) => tracing::info!("client {peer} disconnected"),
            Err(e) => tracing::warn!("client {peer}: {e:#}"),
        }
    }
}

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

async fn run_session(session: Session, cfg: &ServeConfig, token: &str) -> Result<()> {
    let (media, mut ctl_tx, mut ctl_rx) = session.split();

    let client_max = match tokio::time::timeout(Duration::from_secs(5), ctl_rx.recv()).await {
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
            capabilities.max_monitors
        }
        Ok(Ok(other)) => bail!("expected Hello, got {other:?}"),
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!("no Hello within 5 s"),
    };

    // Small queue per monitor: if the network can't keep up we'd rather
    // drop (→ IDR) than let latency pile up (TZ §6).
    let max = cfg.max_monitors.min(client_max).max(1);
    let (tx, rx) = mpsc::channel(2 * max as usize);
    let (layouts_tx, layouts) = mpsc::unbounded_channel();
    let mut monitors =
        tokio::task::block_in_place(|| Monitors::new(cfg.monitor.clone(), max, tx, layouts_tx))?;
    let d = &cfg.monitor;
    tokio::task::block_in_place(|| monitors.add(d.mode, d.scale))?;
    // Only once VR-1 exists, so the desktop always has a monitor.
    let physical = if cfg.disable_physical {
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

    let result = stream(&media, &mut ctl_tx, &mut ctl_rx, &mut monitors, rx, layouts).await;
    // Every exit path ends here (TZ §4.2): physical monitors back on (and
    // workspaces back) first, then the VR monitors go — joining pipelines
    // can take a frame, so off the async threads.
    tokio::task::spawn_blocking(move || {
        drop(physical);
        drop(monitors);
    })
    .await?;
    result
}

async fn stream(
    media: &MediaChannel,
    ctl_tx: &mut ControlSender,
    ctl_rx: &mut ControlReceiver,
    monitors: &mut Monitors,
    mut rx: mpsc::Receiver<EncodedFrame>,
    mut layouts: mpsc::UnboundedReceiver<Started>,
) -> Result<()> {
    let mut frame_ids: HashMap<MonitorId, u32> = HashMap::new();
    let (mut sent_frames, mut sent_bytes, mut last_report) =
        (0u64, 0u64, tokio::time::Instant::now());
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
            frame = rx.recv() => {
                let Some(f) = frame else { bail!("video pipelines stopped") };
                let max = media.max_datagram();
                let id = frame_ids.entry(f.monitor).or_insert(0);
                for m in packetize(f.monitor, *id, f.timestamp_us, f.key, &f.data, max) {
                    media.send(&m)?;
                }
                *id = id.wrapping_add(1);
                sent_frames += 1;
                sent_bytes += f.data.len() as u64;
                if last_report.elapsed() >= Duration::from_secs(5) {
                    let secs = last_report.elapsed().as_secs_f64();
                    tracing::info!(
                        "sent {:.1} fps ({} monitors), {:.2} Mbit/s, rtt {:.1} ms",
                        sent_frames as f64 / secs,
                        monitors.count(),
                        sent_bytes as f64 * 8.0 / secs / 1e6,
                        media.rtt().as_secs_f64() * 1e3
                    );
                    (sent_frames, sent_bytes, last_report) = (0, 0, tokio::time::Instant::now());
                }
            }
            msg = ctl_rx.recv() => match msg? {
                Some(Control::RecoveryRequest { monitor_id }) => monitors.request_idr(monitor_id),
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
                    match tokio::task::block_in_place(|| monitors.add(mode, scale_milli as f64 / 1000.0)) {
                        Ok(Some(id)) => tracing::info!("client: added VR-{}", id.0 + 1),
                        Ok(None) => tracing::info!("client: add refused, already {} monitors", monitors.count()),
                        Err(e) => tracing::warn!("add monitor: {e:#}"),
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
            base_x,
            slots: BTreeMap::new(),
            frames,
            layouts,
            backend,
            deferred: None,
        })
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

    /// Positions for a set of (slot, mode, scale): flush, left to right by rank.
    fn arrange(&self, members: &[(MonitorId, Mode, f64)]) -> BTreeMap<MonitorId, Position> {
        let mut sorted = members.to_vec();
        sorted.sort_by_key(|(id, ..)| Self::rank(*id));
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

    /// Moves the streaming slots (except `except`) to their place in
    /// `target`, now: rightward moves rightmost-first, then leftward moves
    /// leftmost-first, so a monitor only ever moves into free space. A
    /// position-only change doesn't disturb capture (checked live), so no
    /// pipeline restart. Blocking (IPC).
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
            let slot = self.slots.get_mut(&id).expect("present");
            if let Some(st) = slot.started.as_mut() {
                self.backend
                    .configure_output(&st.output, slot.mode, pos, slot.scale)?;
                st.position = pos;
            } else {
                // Not streaming yet: let its pipeline apply it.
                slot.pipeline
                    .request_reconfigure(slot.mode, slot.scale, pos);
            }
            slot.position = pos;
        }
        Ok(())
    }

    /// Adds the lowest free slot; `None` at the limit. Blocking.
    fn add(&mut self, mode: Mode, scale: f64) -> Result<Option<MonitorId>> {
        let Some(id) = (0..self.max)
            .map(MonitorId)
            .find(|id| !self.slots.contains_key(id))
        else {
            return Ok(None);
        };
        let mut members = self.members();
        members.push((id, mode, scale));
        let target = self.arrange(&members);
        // Make room first (e.g. VR-3 goes left of VR-1, which shifts right),
        // then create the new monitor in the freed space.
        self.move_now(&target, None)?;
        let cfg = PipelineConfig {
            id,
            position: target[&id],
            mode,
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
        Ok(true)
    }

    /// Changes a slot's mode in place. Growing: neighbours make room first.
    /// Shrinking: they close the gap once it has actually shrunk (`started`).
    fn set_mode(&mut self, id: MonitorId, mode: Mode, scale: f64) -> Result<()> {
        let Some(slot) = self.slots.get(&id) else {
            bail!("no VR-{}", id.0 + 1)
        };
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
        slot.pipeline
            .request_reconfigure(mode, scale, slot.position);
        Ok(())
    }

    fn request_idr(&self, id: MonitorId) {
        if let Some(slot) = self.slots.get(&id) {
            slot.pipeline.request_idr();
        }
    }

    /// Records a pipeline report; true if the layout should be re-sent.
    fn started(&mut self, s: Started) -> Result<bool> {
        let id = s.id;
        let Some(slot) = self.slots.get_mut(&id) else {
            return Ok(false);
        }; // removed meanwhile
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
