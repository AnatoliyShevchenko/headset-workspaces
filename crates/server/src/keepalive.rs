//! Keep-alive layer for headless outputs (TZ §4.5.1).
//!
//! Hyprland only sends frame callbacks when it repaints an output, and an
//! idle headless output is repainted every few seconds at best, so clients
//! that wait for a callback before drawing (kitty) lag by 1–3 s. A 1×1
//! fully transparent overlay surface that commits 1 px of damage on every
//! frame callback keeps the output repainting at its refresh rate.
//! Compositor-independent: plain wlr-layer-shell.

use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{self, ZwlrLayerShellV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, ZwlrLayerSurfaceV1,
};

pub struct KeepAlive {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl KeepAlive {
    /// Starts ticking on the output named `output`. Returns once the
    /// surface is configured and the first frame is committed.
    pub fn start(output: &str) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = {
            let (stop, output) = (stop.clone(), output.to_owned());
            std::thread::Builder::new()
                .name(format!("keepalive-{output}"))
                .spawn(move || {
                    if let Err(e) = run(&output, &stop, &ready_tx) {
                        let _ = ready_tx.send(Err(e));
                    }
                })?
        };
        ready_rx.recv().context("keep-alive thread exited")??;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // The thread notices on its next frame callback (≤ one refresh
        // interval) or when the output goes away (`closed`).
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(output: &str, stop: &AtomicBool, ready: &std::sync::mpsc::Sender<Result<()>>) -> Result<()> {
    let conn = Connection::connect_to_env().context("connect to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let mut state = State::default();

    for g in globals.contents().clone_list() {
        if g.interface == "wl_output" && g.version >= 4 {
            let idx = state.outputs.len();
            let o: WlOutput = globals.registry().bind(g.name, 4, &qh, idx);
            state.outputs.push((o, None));
        }
    }
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ())?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
    let layer_shell: ZwlrLayerShellV1 = globals
        .bind(&qh, 1..=4, ())
        .context("compositor lacks zwlr_layer_shell_v1")?;
    queue.roundtrip(&mut state)?;

    let wl_output = state
        .outputs
        .iter()
        .find(|(_, n)| n.as_deref() == Some(output))
        .map(|(o, _)| o.clone())
        .with_context(|| format!("no output {output}"))?;

    // 1×1 ARGB8888, fully transparent.
    let fd = rustix::fs::memfd_create("hw-keepalive", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&fd, 4)?;
    let pool: WlShmPool = shm.create_pool(fd.as_fd(), 4, &qh, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &qh, ());
    pool.destroy();

    let surface = compositor.create_surface(&qh, ());
    let empty: WlRegion = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty)); // clicks pass through
    empty.destroy();

    let layer = layer_shell.get_layer_surface(
        &surface,
        Some(&wl_output),
        zwlr_layer_shell_v1::Layer::Overlay,
        "headset-workspaces-keepalive".into(),
        &qh,
        (),
    );
    layer.set_size(1, 1);
    layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    surface.commit();

    while !state.configured {
        if state.closed {
            bail!("layer surface closed before configure");
        }
        queue.blocking_dispatch(&mut state)?;
    }

    let tick = |state: &mut State| {
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 1, 1);
        surface.frame(&qh, ());
        surface.commit();
        state.frame_done = false;
    };
    tick(&mut state);
    queue.flush()?;
    let _ = ready.send(Ok(()));

    while !stop.load(Ordering::SeqCst) && !state.closed {
        queue.blocking_dispatch(&mut state)?;
        if state.frame_done && !stop.load(Ordering::SeqCst) {
            tick(&mut state);
        }
    }
    layer.destroy();
    surface.destroy();
    buffer.destroy();
    queue.roundtrip(&mut state)?;
    Ok(())
}

#[derive(Default)]
struct State {
    outputs: Vec<(WlOutput, Option<String>)>,
    configured: bool,
    closed: bool,
    frame_done: bool,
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

impl Dispatch<WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.outputs[*idx].1 = Some(name);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_done = true;
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ZwlrLayerShellV1);
