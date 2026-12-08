//! A Bluetooth keyboard and mouse connected to the headset, as the
//! desktop's keyboard and mouse. Everything arrives in the NativeActivity
//! input queue (checked: every key with its Linux scan code, Super and
//! Esc included; mouse motion with relative deltas, buttons, wheel).

use android_activity::input::{
    Axis, ButtonState, InputEvent, KeyAction, Keycode, MotionAction, Source,
};
use headset_workspaces_protocol::{MouseButton, PointerEvent};

/// Pixels of scrolling per wheel notch.
const SCROLL_PX: f32 = 50.0;

/// What to send for one input event.
pub enum Out {
    Key { code: u32, pressed: bool },
    Pointer(PointerEvent),
}

#[derive(Default)]
pub struct Peripherals {
    /// Mouse buttons held (Android bits), to send press / release edges.
    buttons: u32,
}

impl Peripherals {
    /// Translates `e`. `None`: not ours — the system handles it (the
    /// headset's volume buttons, controllers, …).
    pub fn translate(&mut self, e: &InputEvent) -> Option<Vec<Out>> {
        match e {
            InputEvent::KeyEvent(k) => {
                let headset_button = matches!(
                    k.key_code(),
                    Keycode::VolumeUp
                        | Keycode::VolumeDown
                        | Keycode::VolumeMute
                        | Keycode::Power
                        | Keycode::Home
                );
                if headset_button || k.scan_code() <= 0 || k.source() != Source::Keyboard {
                    return None;
                }
                // The desktop repeats held keys itself.
                let pressed = match k.action() {
                    KeyAction::Down if k.repeat_count() == 0 => true,
                    KeyAction::Down => return Some(Vec::new()),
                    KeyAction::Up => false,
                    _ => return Some(Vec::new()),
                };
                Some(vec![Out::Key {
                    code: k.scan_code() as u32,
                    pressed,
                }])
            }
            InputEvent::MotionEvent(m) if m.source() == Source::Mouse => {
                let mut out = Vec::new();
                let p = m.pointer_at_index(0);
                match m.action() {
                    MotionAction::HoverMove | MotionAction::Move => {
                        let (dx, dy) =
                            (p.axis_value(Axis::RelativeX), p.axis_value(Axis::RelativeY));
                        if dx != 0.0 || dy != 0.0 {
                            out.push(Out::Pointer(PointerEvent::Relative { dx, dy }));
                        }
                    }
                    MotionAction::Scroll => {
                        let v = p.axis_value(Axis::Vscroll);
                        if v != 0.0 {
                            // Android: positive = away from the user (up).
                            out.push(Out::Pointer(PointerEvent::Scroll {
                                pixels: -v * SCROLL_PX,
                            }));
                        }
                    }
                    _ => {}
                }
                // Button edges from the state, whatever the action says.
                let now = m.button_state().0;
                for (bit, button) in [
                    (ButtonState(1).0, MouseButton::Left),
                    (ButtonState(2).0, MouseButton::Right),
                    (ButtonState(4).0, MouseButton::Middle),
                ] {
                    if (now ^ self.buttons) & bit != 0 {
                        out.push(Out::Pointer(PointerEvent::Button {
                            button,
                            pressed: now & bit != 0,
                        }));
                    }
                }
                self.buttons = now;
                Some(out)
            }
            _ => None,
        }
    }
}
