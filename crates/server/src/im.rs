//! Knowing when a text field on the desktop has focus, so the headset can
//! show its keyboard by itself: the server is the session's input method
//! (`zwp_input_method_v2`); the compositor tells it when an app's
//! text-input is enabled (`activate`) or not (`deactivate`), applied on
//! `done`.
//!
//! Works with apps on text-input-v3 (GTK, Qt, foot; Chromium/Electron with
//! `--enable-wayland-ime`), not XWayland. Only one input method per seat:
//! with fcitx5/ibus running the compositor says `unavailable` and this just
//! stays quiet.

use std::thread::JoinHandle;

use anyhow::{Context, Result};
use tokio::sync::mpsc::UnboundedSender;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_manager_v2::ZwpInputMethodManagerV2;
use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::{
    self, ZwpInputMethodV2,
};

pub struct InputMethod {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl InputMethod {
    /// Reports focus changes (`true` = a text field is active) on `tx`.
    pub fn start(tx: UnboundedSender<bool>) -> Result<Self> {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("input-method".into())
                .spawn(move || {
                    if let Err(e) = run(&tx, &stop, &ready_tx) {
                        let _ = ready_tx.send(Err(e));
                    }
                })?
        };
        ready_rx.recv().context("input method thread exited")??;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for InputMethod {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct State {
    tx: UnboundedSender<bool>,
    /// Pending (until `done`) and applied state.
    pending: bool,
    active: bool,
    unavailable: bool,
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

impl Dispatch<ZwpInputMethodV2, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_v2::Event::Activate => state.pending = true,
            zwp_input_method_v2::Event::Deactivate => state.pending = false,
            zwp_input_method_v2::Event::Done => {
                if state.pending != state.active {
                    state.active = state.pending;
                    tracing::debug!(
                        "text field {}",
                        if state.active { "focused" } else { "left" }
                    );
                    let _ = state.tx.send(state.active);
                }
            }
            zwp_input_method_v2::Event::Unavailable => {
                tracing::info!(
                    "another input method is running (fcitx5/ibus?): the headset keyboard won't open by itself"
                );
                state.unavailable = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ZwpInputMethodManagerV2);

fn run(
    tx: &UnboundedSender<bool>,
    stop: &std::sync::atomic::AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    let conn = Connection::connect_to_env().context("connect to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let seat: WlSeat = globals.bind(&qh, 1..=7, ())?;
    let manager: ZwpInputMethodManagerV2 = globals
        .bind(&qh, 1..=1, ())
        .context("compositor lacks zwp_input_method_manager_v2")?;
    let im = manager.get_input_method(&seat, &qh, ());
    let mut state = State {
        tx: tx.clone(),
        pending: false,
        active: false,
        unavailable: false,
    };
    queue.roundtrip(&mut state)?;
    let _ = ready.send(Ok(()));

    // Wake up now and then to notice `stop` (events are rare).
    use std::os::fd::AsFd;
    while !stop.load(std::sync::atomic::Ordering::SeqCst) && !state.unavailable {
        queue.flush()?;
        let Some(guard) = queue.prepare_read() else {
            queue.dispatch_pending(&mut state)?;
            continue;
        };
        let fd = guard.connection_fd().as_fd().try_clone_to_owned()?;
        let mut fds = [rustix::event::PollFd::new(
            &fd,
            rustix::event::PollFlags::IN,
        )];
        let timeout = rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: 200_000_000,
        };
        if rustix::event::poll(&mut fds, Some(&timeout))? > 0 {
            guard.read()?;
        } else {
            drop(guard);
        }
        queue.dispatch_pending(&mut state)?;
    }
    im.destroy();
    let _ = queue.roundtrip(&mut state);
    Ok(())
}
