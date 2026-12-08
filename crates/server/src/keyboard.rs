//! A physical keyboard on the headset as a keyboard of the desktop: a
//! `zwp_virtual_keyboard_v1` with the session's layout (Hyprland's
//! `input:kb_layout` / `kb_variant` / `kb_options`, compiled with
//! libxkbcommon), keys pressed by Linux key code. The modifier and layout
//! state is kept here with xkbcommon and sent along, so Shift, Ctrl, the
//! layout switch (e.g. `grp:alt_shift_toggle`) and shortcuts behave as on
//! the desktop's own keyboard.
//!
//! Separate from `vkbd` (text from the headset's on-screen keyboard),
//! which swaps keymaps per batch.

use std::io::Write;
use std::os::fd::AsFd;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use xkbcommon::xkb;

use crate::backend::hyprland::HyprlandBackend;

pub struct PhysicalKeyboard {
    tx: Option<Sender<(u32, bool)>>,
    thread: Option<JoinHandle<()>>,
}

impl PhysicalKeyboard {
    pub fn start() -> Result<Self> {
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel();
        let thread = std::thread::Builder::new()
            .name("keyboard".into())
            .spawn(move || {
                // xkbcommon objects stay on this thread (not Send).
                let result = session_keymap().and_then(|keymap| run(&keymap, rx, &ready_tx));
                if let Err(e) = result {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        ready_rx.recv().context("keyboard thread exited")??;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    /// A key went down / up (Linux key code).
    pub fn key(&self, code: u32, pressed: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send((code, pressed));
        }
    }
}

impl Drop for PhysicalKeyboard {
    fn drop(&mut self) {
        drop(self.tx.take()); // the thread lets go of held keys and ends
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The session's keymap: Hyprland's layout options compiled by xkbcommon.
fn session_keymap() -> Result<xkb::Keymap> {
    let h = HyprlandBackend::connect()?;
    let opt = |name: &str| -> String {
        h.request(&format!("j/getoption input:{name}"))
            .ok()
            .and_then(|r| serde_json::from_str::<serde_json::Value>(&r).ok())
            .and_then(|v| v.get("str").and_then(|s| s.as_str()).map(str::to_owned))
            .unwrap_or_default()
            .replace(' ', "") // "us, ru" → "us,ru"
    };
    let (layout, variant, model, options, rules) = (
        opt("kb_layout"),
        opt("kb_variant"),
        opt("kb_model"),
        opt("kb_options"),
        opt("kb_rules"),
    );
    tracing::info!("keyboard layout {layout:?} variant {variant:?} options {options:?}");
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    xkb::Keymap::new_from_names(
        &ctx,
        &rules,
        &model,
        &layout,
        &variant,
        (!options.is_empty()).then_some(options),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .context("compile the keyboard layout (xkbcommon)")
}

struct State;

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

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);

fn run(keymap: &xkb::Keymap, rx: Receiver<(u32, bool)>, ready: &Sender<Result<()>>) -> Result<()> {
    let conn = Connection::connect_to_env().context("connect to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let seat: WlSeat = globals.bind(&qh, 1..=7, ())?;
    let manager: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .context("compositor lacks zwp_virtual_keyboard_manager_v1")?;
    let kb = manager.create_virtual_keyboard(&seat, &qh, ());

    let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    let fd = rustix::fs::memfd_create("hw-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = std::fs::File::from(fd);
    file.write_all(text.as_bytes())?;
    file.write_all(&[0])?;
    kb.keymap(1, file.as_fd(), text.len() as u32 + 1); // 1 = XKB_V1
    let mut state = xkb::State::new(keymap);
    let mut mods = (0, 0, 0, 0);
    kb.modifiers(0, 0, 0, 0);
    queue.roundtrip(&mut State)?;
    let _ = ready.send(Ok(()));

    let start = std::time::Instant::now();
    let mut held: Vec<u32> = Vec::new();
    for (code, pressed) in rx {
        let t = start.elapsed().as_millis() as u32;
        kb.key(t, code, pressed as u32);
        if pressed {
            held.push(code);
        } else {
            held.retain(|&c| c != code);
        }
        let dir = if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        state.update_key(xkb::Keycode::new(code + 8), dir);
        let now = (
            state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            state.serialize_mods(xkb::STATE_MODS_LATCHED),
            state.serialize_mods(xkb::STATE_MODS_LOCKED),
            state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        );
        if now != mods {
            mods = now;
            kb.modifiers(now.0, now.1, now.2, now.3);
        }
        conn.flush()?;
    }
    // Session over: nothing may stay pressed on the desktop.
    let t = start.elapsed().as_millis() as u32;
    for code in held {
        kb.key(t, code, 0);
    }
    kb.modifiers(0, 0, mods.2, mods.3);
    kb.destroy();
    queue.roundtrip(&mut State)?;
    Ok(())
}
