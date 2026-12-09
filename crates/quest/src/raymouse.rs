//! The controller ray as a mouse on the monitors.
//!
//! A hand is "pointing" while its index finger rests on the trigger
//! (capacitive touch), so controllers lying on the desk never move the
//! cursor. Then the spot where its ray meets a monitor (flat quad or
//! cylinder slice) is sent as an absolute position on that monitor;
//! trigger = left button, grip + trigger = right button, stick = smooth
//! scrolling, faster the further it's pushed.

use headset_workspaces_protocol::{MonitorId, MouseButton, PointerEvent};
use openxr as xr;

use crate::arc::Placed;
use crate::controls::{Pointer, Ray};
use crate::panel::{conj, rot, sub};

/// Smaller moves (fraction of the monitor) are hand tremor: not sent.
const DEADBAND: f32 = 0.0004;
/// Exponential smoothing of the spot (0 = frozen, 1 = raw).
const SMOOTH: f32 = 0.75;
/// Scrolling speed, pixels per second: slow just past the dead zone,
/// quadratic up to the maximum at full deflection.
const SCROLL_MIN: f32 = 150.0;
const SCROLL_MAX: f32 = 4000.0;
const STICK_DEADZONE: f32 = 0.2;
/// How far back a press takes the cursor (the trigger's jerk).
const PRESS_LOOKBACK: std::time::Duration = std::time::Duration::from_millis(80);
/// How far (fraction of the monitor, ≈ 12 px at 1920) the ray may wander
/// during a press before it counts as a drag.
const PRESS_SLOP: f32 = 0.006;

/// Where a ray meets a monitor.
#[derive(Debug, Clone, Copy)]
pub struct Spot {
    pub monitor: MonitorId,
    /// 0…1 from the monitor's top left.
    pub x: f32,
    pub y: f32,
    /// Distance along the ray, metres.
    pub t: f32,
}

#[derive(Default)]
pub struct RayMouse {
    /// Hand that moves the cursor (last one pointing).
    hand: Option<usize>,
    /// Last spot sent (smoothed).
    sent: Option<Spot>,
    /// Mouse button held down by the trigger (left, or right with grip).
    pressed: Option<MouseButton>,
    was_trigger: [bool; 2],
    scroll: f32,
    /// Recent smoothed spots (for `PRESS_LOOKBACK`).
    trail: std::collections::VecDeque<(std::time::Instant, Spot)>,
    /// Where the held button went down; the cursor stays until the ray
    /// leaves `PRESS_SLOP`.
    anchor: Option<Spot>,
}

impl RayMouse {
    /// `panel_t`: how far each hand's ray hits the control panel (it wins
    /// when nearer). Returns the events to send and the beam (ray origin,
    /// length) to draw.
    pub fn update(
        &mut self,
        pointers: &[Pointer; 2],
        placed: &[Placed],
        curve: f32,
        panel_t: [Option<f32>; 2],
        dt: f32,
    ) -> (Vec<PointerEvent>, Option<(Ray, f32)>) {
        let spots: Vec<Option<(Ray, Spot)>> = (0..2)
            .map(|h| {
                let p = &pointers[h];
                let ray = p.ray.filter(|_| p.touch)?;
                let spot = placed
                    .iter()
                    .filter_map(|m| hit(m, curve, ray))
                    .min_by(|a, b| a.t.total_cmp(&b.t))?;
                if panel_t[h].is_some_and(|t| t < spot.t) {
                    return None;
                }
                Some((ray, spot))
            })
            .collect();
        // Keep the current hand while it points; else whichever does.
        if self.hand.is_none_or(|h| spots[h].is_none()) {
            self.hand = (0..2).rev().find(|&h| spots[h].is_some()).or(self.hand);
        }
        let mut events = Vec::new();
        let Some(hand) = self.hand else {
            return (events, None);
        };
        let p = &pointers[hand];
        let current = spots[hand];

        let now = std::time::Instant::now();
        let smoothed = current.map(|(_, s)| match self.sent {
            Some(prev) if prev.monitor == s.monitor => Spot {
                x: prev.x + (s.x - prev.x) * SMOOTH,
                y: prev.y + (s.y - prev.y) * SMOOTH,
                ..s
            },
            _ => s,
        });
        match smoothed {
            Some(s) => self.trail.push_back((now, s)),
            None => self.trail.clear(),
        }
        while self
            .trail
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > PRESS_LOOKBACK * 2)
        {
            self.trail.pop_front();
        }

        // Trigger: left button, or right with grip (decided on press);
        // press only on a monitor, release always. Pulling it jerks the
        // controller, so the press goes where the cursor was just before
        // and the cursor holds there until the ray really moves (a drag).
        let was = std::mem::replace(&mut self.was_trigger[hand], p.trigger);
        if p.trigger && !was && current.is_some() && self.pressed.is_none() {
            let button = if p.grip {
                MouseButton::Right
            } else {
                MouseButton::Left
            };
            let before = self
                .trail
                .iter()
                .rev()
                .find(|(t, _)| now.duration_since(*t) >= PRESS_LOOKBACK)
                .or(self.trail.front())
                .map(|&(_, s)| s)
                .filter(|b| smoothed.is_some_and(|s| s.monitor == b.monitor));
            if let Some(b) = before.or(self.sent) {
                events.push(PointerEvent::Move {
                    monitor: b.monitor,
                    x: b.x,
                    y: b.y,
                });
                self.sent = Some(b);
                self.anchor = Some(b);
            }
            self.pressed = Some(button);
            events.push(PointerEvent::Button {
                button,
                pressed: true,
            });
        } else if !p.trigger
            && let Some(button) = self.pressed.take()
        {
            events.push(PointerEvent::Button {
                button,
                pressed: false,
            });
            self.anchor = None;
        }

        if let Some(s) = smoothed {
            if let Some(a) = self.anchor
                && (a.monitor != s.monitor
                    || (a.x - s.x).abs() > PRESS_SLOP
                    || (a.y - s.y).abs() > PRESS_SLOP)
            {
                self.anchor = None; // a real drag
            }
            let moved = self.anchor.is_none()
                && self.sent.is_none_or(|prev| {
                    prev.monitor != s.monitor
                        || (prev.x - s.x).abs() > DEADBAND
                        || (prev.y - s.y).abs() > DEADBAND
                });
            if moved {
                events.push(PointerEvent::Move {
                    monitor: s.monitor,
                    x: s.x,
                    y: s.y,
                });
                self.sent = Some(s);
            }
        }

        // Scrolling: speed grows with the square of the deflection.
        let deflection = (p.stick_y.abs() - STICK_DEADZONE) / (1.0 - STICK_DEADZONE);
        if current.is_some() && deflection > 0.0 {
            let speed = SCROLL_MIN + (SCROLL_MAX - SCROLL_MIN) * deflection * deflection;
            self.scroll += -p.stick_y.signum() * speed * dt;
            // whole pixels; the rest carries over
            let px = self.scroll.trunc();
            if px != 0.0 {
                self.scroll -= px;
                events.push(PointerEvent::Scroll { pixels: px });
            }
        } else {
            self.scroll = 0.0;
        }

        (events, current.map(|(r, s)| (r, s.t)))
    }
}

/// Where `ray` meets monitor `m` (front side), if it does.
fn hit(m: &Placed, curve: f32, ray: Ray) -> Option<Spot> {
    let (w, h) = (m.size.width, m.size.height);
    let c = m.pose.position;
    let (u, v, t) = if curve <= 0.0 {
        // Flat quad facing +Z in its own frame.
        let inv = conj(m.pose.orientation);
        let o = rot(inv, sub(ray.origin, c));
        let d = rot(inv, ray.dir);
        if d.z >= -1e-4 || o.z <= 0.0 {
            return None;
        }
        let t = -o.z / d.z;
        let (x, y) = (o.x + d.x * t, o.y + d.y * t);
        (x / w + 0.5, 0.5 - y / h, t)
    } else {
        // Vertical cylinder of radius `curve` whose axis sits `curve`
        // towards the user from the panel centre; the user is inside it.
        let (sy, cy) = m.yaw.sin_cos();
        let axis = xr::Vector3f {
            x: c.x + sy * curve,
            y: 0.0,
            z: c.z + cy * curve,
        };
        let (ox, oz) = (ray.origin.x - axis.x, ray.origin.z - axis.z);
        let (dx, dz) = (ray.dir.x, ray.dir.z);
        let a = dx * dx + dz * dz;
        if a < 1e-8 {
            return None;
        }
        let b = 2.0 * (ox * dx + oz * dz);
        let cc = ox * ox + oz * oz - curve * curve;
        let disc = b * b - 4.0 * a * cc;
        if disc < 0.0 {
            return None;
        }
        let t = (-b + disc.sqrt()) / (2.0 * a); // far side: the panel
        if t <= 0.0 {
            return None;
        }
        let (hx, hz) = (ox + dx * t, oz + dz * t);
        // Angle from the panel centre's direction (−sin, −cos), to the
        // right (cos, −sin) positive.
        let along = hx * -sy + hz * -cy;
        let right = hx * cy + hz * -sy;
        let theta = right.atan2(along);
        let y = ray.origin.y + ray.dir.y * t - c.y;
        (0.5 + theta * curve / w, 0.5 - y / h, t)
    };
    ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some(Spot {
        monitor: m.id,
        x: u,
        y: v,
        t,
    })
}
