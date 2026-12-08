//! The controller ray as a mouse: a `zwlr_virtual_pointer_v1` bound to
//! each VR output (`create_virtual_pointer_with_output`), so an absolute
//! position 0…1 maps onto that monitor whatever its mode or place.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use headset_workspaces_protocol::MouseButton;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

/// Absolute positions are sent in these units per monitor side.
const EXTENT: u32 = 65535;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

pub enum Cmd {
    /// Output name, position 0…1.
    Move(String, f32, f32),
    /// Relative motion, pixels (a mouse on the headset).
    Relative(f32, f32),
    Button(MouseButton, bool),
    /// Pixels, positive = down.
    Scroll(f32),
}

pub struct VirtualPointer {
    tx: Option<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl VirtualPointer {
    pub fn start() -> Result<Self> {
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel();
        let thread = std::thread::Builder::new()
            .name("vptr".into())
            .spawn(move || {
                if let Err(e) = run(rx, &ready_tx) {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        ready_rx.recv().context("virtual pointer thread exited")??;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    pub fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }
}

impl Drop for VirtualPointer {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Default)]
struct State {
    /// wl_output global name → (proxy, output name once known).
    outputs: HashMap<u32, (WlOutput, Option<String>)>,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(o) = state.outputs.get_mut(global)
        {
            o.1 = Some(name);
        }
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);

/// Binds outputs that appeared since the last look (new VR monitors).
fn refresh_outputs(
    globals: &GlobalList,
    state: &mut State,
    queue: &mut EventQueue<State>,
) -> Result<()> {
    let qh = queue.handle();
    let mut added = false;
    for g in globals.contents().clone_list() {
        if g.interface == "wl_output" && g.version >= 4 && !state.outputs.contains_key(&g.name) {
            let o: WlOutput = globals.registry().bind(g.name, 4, &qh, g.name);
            state.outputs.insert(g.name, (o, None));
            added = true;
        }
    }
    if added {
        queue.roundtrip(state)?;
    }
    Ok(())
}

fn run(rx: Receiver<Cmd>, ready: &Sender<Result<()>>) -> Result<()> {
    let conn = Connection::connect_to_env().context("connect to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let mut state = State::default();
    let seat: WlSeat = globals.bind(&qh, 1..=7, ())?;
    let manager: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 2..=2, ())
        .context("compositor lacks zwlr_virtual_pointer_manager_v1 v2")?;
    refresh_outputs(&globals, &mut state, &mut queue)?;
    let _ = ready.send(Ok(()));

    let start = std::time::Instant::now();
    let now = || start.elapsed().as_millis() as u32;
    // One pointer per output; the last one moved gets buttons and wheel.
    let mut pointers: HashMap<String, ZwlrVirtualPointerV1> = HashMap::new();
    let mut current: Option<ZwlrVirtualPointerV1> = None;
    let mut free: Option<ZwlrVirtualPointerV1> = None;
    for cmd in rx {
        match cmd {
            Cmd::Move(output, x, y) => {
                if !pointers.contains_key(&output) {
                    queue.roundtrip(&mut state)?; // new wl_output globals
                    refresh_outputs(&globals, &mut state, &mut queue)?;
                    let Some((o, _)) = state
                        .outputs
                        .values()
                        .find(|(_, n)| n.as_deref() == Some(output.as_str()))
                    else {
                        tracing::debug!("pointer: no output {output} (yet)");
                        continue;
                    };
                    let p =
                        manager.create_virtual_pointer_with_output(Some(&seat), Some(o), &qh, ());
                    pointers.insert(output.clone(), p);
                }
                let p = &pointers[&output];
                let ux = (x.clamp(0.0, 1.0) * EXTENT as f32) as u32;
                let uy = (y.clamp(0.0, 1.0) * EXTENT as f32) as u32;
                p.motion_absolute(now(), ux, uy, EXTENT, EXTENT);
                p.frame();
                current = Some(p.clone());
            }
            Cmd::Relative(dx, dy) => {
                // One pointer not bound to an output: moves across all.
                let p = free
                    .get_or_insert_with(|| manager.create_virtual_pointer(Some(&seat), &qh, ()));
                p.motion(now(), dx as f64, dy as f64);
                p.frame();
                current = Some(p.clone());
            }
            Cmd::Button(b, pressed) => {
                if let Some(p) = &current {
                    let code = match b {
                        MouseButton::Left => BTN_LEFT,
                        MouseButton::Right => BTN_RIGHT,
                        MouseButton::Middle => BTN_MIDDLE,
                    };
                    let st = if pressed {
                        ButtonState::Pressed
                    } else {
                        ButtonState::Released
                    };
                    p.button(now(), code, st);
                    p.frame();
                }
            }
            Cmd::Scroll(n) => {
                if let Some(p) = &current {
                    let t = now();
                    // continuous (touchpad-like): smooth in browsers, terminals
                    p.axis_source(AxisSource::Continuous);
                    p.axis(t, Axis::VerticalScroll, n as f64);
                    p.frame();
                }
            }
        }
        conn.flush()?;
    }
    for p in pointers.into_values().chain(free) {
        p.destroy();
    }
    queue.roundtrip(&mut state)?;
    Ok(())
}
