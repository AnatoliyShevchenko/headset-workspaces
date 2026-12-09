//! Typing text from the headset keyboard into the focused window
//! (`zwp_virtual_keyboard_v1`, as `wtype` does): for each batch, a keymap
//! with exactly the keysyms needed is uploaded, then keys are pressed. So
//! any script or emoji types right, whatever the desktop's layout.

use std::collections::HashMap;
use std::io::Write;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use headset_workspaces_protocol::{TextKey, TextOp};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

/// At most this many distinct keysyms per keymap (keycodes 9…255).
const MAX_KEYS: usize = 240;

pub struct VirtualKeyboard {
    tx: Option<Sender<Vec<TextOp>>>,
    thread: Option<JoinHandle<()>>,
}

impl VirtualKeyboard {
    pub fn start() -> Result<Self> {
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel();
        let thread = std::thread::Builder::new()
            .name("vkbd".into())
            .spawn(move || {
                if let Err(e) = run(rx, &ready_tx) {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        ready_rx
            .recv()
            .context("virtual keyboard thread exited")??;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    pub fn type_ops(&self, ops: Vec<TextOp>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(ops);
        }
    }
}

impl Drop for VirtualKeyboard {
    fn drop(&mut self) {
        drop(self.tx.take()); // the thread's recv() ends
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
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

/// A key to press: an xkb keysym name.
fn keysym_of_char(c: char) -> String {
    match c {
        '\n' | '\r' => "Return".into(),
        '\t' => "Tab".into(),
        c => format!("U{:04X}", c as u32),
    }
}

fn keysym_of_key(k: TextKey) -> &'static str {
    match k {
        TextKey::Enter => "Return",
        TextKey::Tab => "Tab",
        TextKey::Escape => "Escape",
        TextKey::Left => "Left",
        TextKey::Right => "Right",
        TextKey::Up => "Up",
        TextKey::Down => "Down",
        TextKey::Home => "Home",
        TextKey::End => "End",
    }
}

/// The batch as a list of keysyms to press in order.
fn presses(ops: &[TextOp]) -> Vec<String> {
    let mut out = Vec::new();
    for op in ops {
        match op {
            TextOp::Type(s) => out.extend(s.chars().map(keysym_of_char)),
            TextOp::Backspace(n) => {
                out.extend(std::iter::repeat_n("BackSpace".to_owned(), *n as usize))
            }
            TextOp::Delete(n) => out.extend(std::iter::repeat_n("Delete".to_owned(), *n as usize)),
            TextOp::Key(k) => out.push(keysym_of_key(*k).to_owned()),
            // Resolved into key presses by `textroute` before they get here.
            TextOp::Preedit(_) | TextOp::Commit(_) | TextOp::Erase(_) => {}
        }
    }
    out
}

/// An XKB keymap with one keycode per keysym (keycode = 9 + index).
fn keymap(keysyms: &[String]) -> String {
    let mut codes = String::new();
    let mut symbols = String::new();
    for (i, k) in keysyms.iter().enumerate() {
        codes += &format!("<K{i}> = {};\n", i + 9);
        symbols += &format!("key <K{i}> {{ [ {k} ] }};\n");
    }
    format!(
        "xkb_keymap {{\n\
         xkb_keycodes \"hw\" {{ minimum = 8; maximum = 255;\n{codes}}};\n\
         xkb_types \"hw\" {{ include \"complete\" }};\n\
         xkb_compatibility \"hw\" {{ include \"complete\" }};\n\
         xkb_symbols \"hw\" {{\n{symbols}}};\n\
         }};\n"
    )
}

fn run(rx: Receiver<Vec<TextOp>>, ready: &Sender<Result<()>>) -> Result<()> {
    let conn = Connection::connect_to_env().context("connect to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let seat: WlSeat = globals.bind(&qh, 1..=7, ())?;
    let manager: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .context("compositor lacks zwp_virtual_keyboard_manager_v1")?;
    let kb = manager.create_virtual_keyboard(&seat, &qh, ());
    queue.roundtrip(&mut State)?;
    let _ = ready.send(Ok(()));
    let start = std::time::Instant::now();

    for ops in rx {
        let all = presses(&ops);
        // One keymap per ≤ MAX_KEYS distinct keysyms.
        let mut i = 0;
        while i < all.len() {
            let mut index: HashMap<&str, u32> = HashMap::new();
            let mut list: Vec<String> = Vec::new();
            let mut j = i;
            while j < all.len() {
                let k = all[j].as_str();
                if !index.contains_key(k) {
                    if list.len() == MAX_KEYS {
                        break;
                    }
                    index.insert(k, list.len() as u32);
                    list.push(k.to_owned());
                }
                j += 1;
            }
            let text = keymap(&list);
            let fd = rustix::fs::memfd_create("hw-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
            let mut file = std::fs::File::from(fd);
            file.write_all(text.as_bytes())?;
            file.write_all(&[0])?;
            use std::os::fd::AsFd;
            kb.keymap(1, file.as_fd(), text.len() as u32 + 1); // 1 = XKB_V1
            kb.modifiers(0, 0, 0, 0);
            for k in &all[i..j] {
                let code = index[k.as_str()] + 1; // evdev code = keycode − 8
                let t = start.elapsed().as_millis() as u32;
                kb.key(t, code, 1);
                kb.key(t, code, 0);
            }
            queue.roundtrip(&mut State)?;
            i = j;
        }
        tracing::debug!("typed {} key(s)", all.len());
    }
    kb.destroy();
    queue.roundtrip(&mut State)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presses_and_keymap() {
        let ops = vec![
            TextOp::Type("Пр!\n".into()),
            TextOp::Backspace(2),
            TextOp::Key(TextKey::Left),
        ];
        let p = presses(&ops);
        assert_eq!(
            p,
            [
                "U041F",
                "U0440",
                "U0021",
                "Return",
                "BackSpace",
                "BackSpace",
                "Left"
            ]
        );
        let km = keymap(&["U041F".into(), "Return".into()]);
        assert!(km.contains("<K1> = 10;"));
        assert!(km.contains("key <K0> { [ U041F ] };"));
    }
}
