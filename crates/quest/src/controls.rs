//! Touch controller input (OpenXR actions) and where the user is looking.
//!
//! Right hand:
//! - grip + A / grip + B: next / previous mode preset of the monitor you
//!   look at (grip guards against accidental presses);
//! - thumbstick click: recenter the monitors in front of you (TZ §7.3);
//! - grip + thumbstick click: toggle mixed reality (passthrough) / black void.
//!
//! Left hand:
//! - grip + X: add a monitor; grip + hold Y (½ s): remove the one you look
//!   at (not VR-1) — a hold, because grip + Y happens by accident when
//!   picking the controllers up.
//!
//! Either hand: point at the control panel and pull the trigger; ≡ (left
//! menu button) folds / unfolds it. With the index finger on the trigger,
//! the ray is a mouse on the monitors: trigger = left button, grip +
//! trigger = right button, stick up/down = scrolling (faster the further
//! it's pushed).
//!
//! Every action is confirmed by a short vibration.

use openxr as xr;

pub struct Controls {
    set: xr::ActionSet,
    right_grip: xr::Action<bool>,
    a: xr::Action<bool>,
    b: xr::Action<bool>,
    stick: xr::Action<bool>,
    left_grip: xr::Action<bool>,
    x: xr::Action<bool>,
    y: xr::Action<bool>,
    haptic: xr::Action<xr::Haptic>,
    /// Pointing ray and trigger per hand (left, right), for the panel.
    aim: [xr::Action<xr::Posef>; 2],
    aim_space: [xr::Space; 2],
    trigger: [xr::Action<bool>; 2],
    touch: [xr::Action<bool>; 2],
    stick_y: [xr::Action<f32>; 2],
    menu: xr::Action<bool>,
    /// Since when grip + Y is held, and whether that hold already fired.
    y_hold: std::cell::Cell<(Option<std::time::Instant>, bool)>,
}

/// How long grip + Y must be held to remove a monitor.
const REMOVE_HOLD: std::time::Duration = std::time::Duration::from_millis(500);

/// A controller's pointing ray.
#[derive(Debug, Clone, Copy)]
pub struct Ray {
    pub origin: xr::Vector3f,
    /// Unit direction.
    pub dir: xr::Vector3f,
}

/// One hand's pointer this frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pointer {
    pub ray: Option<Ray>,
    /// Trigger held.
    pub trigger: bool,
    /// Index finger on the trigger (capacitive): the hand is pointing.
    pub touch: bool,
    /// Grip held (trigger + grip = right mouse button).
    pub grip: bool,
    /// Thumbstick up/down, −1…1 (up positive).
    pub stick_y: f32,
}

/// Button presses since the last poll.
#[derive(Debug, Default, Clone, Copy)]
pub struct Input {
    pub next_mode: bool,
    pub prev_mode: bool,
    pub recenter: bool,
    pub toggle_passthrough: bool,
    pub add_monitor: bool,
    pub remove_monitor: bool,
    /// Left, right.
    pub pointers: [Pointer; 2],
    pub toggle_panel: bool,
}

type Res<T> = Result<T, String>;

fn err<E: std::fmt::Debug>(what: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{what}: {e:?}")
}

impl Controls {
    /// Creates the actions, suggests Touch controller bindings and attaches
    /// them to the session (once, before the first sync).
    pub fn new(instance: &xr::Instance, session: &xr::Session<xr::OpenGlEs>) -> Res<Self> {
        let set = instance
            .create_action_set("main", "Main", 0)
            .map_err(err("create action set"))?;
        let action = |name: &str, label: &str| {
            set.create_action::<bool>(name, label, &[])
                .map_err(err("create action"))
        };
        let right_grip = action("right_grip", "Right grip")?;
        let a = action("next_mode", "Next mode")?;
        let b = action("prev_mode", "Previous mode")?;
        let stick = action("recenter", "Recenter")?;
        let left_grip = action("left_grip", "Left grip")?;
        let x = action("add_monitor", "Add monitor")?;
        let y = action("remove_monitor", "Remove monitor")?;
        let haptic = set
            .create_action::<xr::Haptic>("haptic", "Haptic", &[])
            .map_err(err("haptic action"))?;
        let pose = |name: &str, label: &str| {
            set.create_action::<xr::Posef>(name, label, &[])
                .map_err(err("create pose action"))
        };
        let aim = [
            pose("aim_left", "Left aim")?,
            pose("aim_right", "Right aim")?,
        ];
        let trigger = [
            action("trigger_left", "Left trigger")?,
            action("trigger_right", "Right trigger")?,
        ];
        let menu = action("toggle_panel", "Show / hide the panel")?;
        let touch = [
            action("touch_left", "Left index on trigger")?,
            action("touch_right", "Right index on trigger")?,
        ];
        let axis = |name: &str, label: &str| {
            set.create_action::<f32>(name, label, &[])
                .map_err(err("create axis action"))
        };
        let stick_y = [
            axis("stick_y_left", "Left stick Y")?,
            axis("stick_y_right", "Right stick Y")?,
        ];

        let path = |p: &str| instance.string_to_path(p).map_err(err("string_to_path"));
        instance
            .suggest_interaction_profile_bindings(
                path("/interaction_profiles/oculus/touch_controller")?,
                &[
                    // bool actions on float grips: the runtime thresholds them
                    xr::Binding::new(&right_grip, path("/user/hand/right/input/squeeze/value")?),
                    xr::Binding::new(&a, path("/user/hand/right/input/a/click")?),
                    xr::Binding::new(&b, path("/user/hand/right/input/b/click")?),
                    xr::Binding::new(&stick, path("/user/hand/right/input/thumbstick/click")?),
                    xr::Binding::new(&left_grip, path("/user/hand/left/input/squeeze/value")?),
                    xr::Binding::new(&x, path("/user/hand/left/input/x/click")?),
                    xr::Binding::new(&y, path("/user/hand/left/input/y/click")?),
                    xr::Binding::new(&haptic, path("/user/hand/right/output/haptic")?),
                    xr::Binding::new(&haptic, path("/user/hand/left/output/haptic")?),
                    xr::Binding::new(&aim[0], path("/user/hand/left/input/aim/pose")?),
                    xr::Binding::new(&aim[1], path("/user/hand/right/input/aim/pose")?),
                    xr::Binding::new(&trigger[0], path("/user/hand/left/input/trigger/value")?),
                    xr::Binding::new(&trigger[1], path("/user/hand/right/input/trigger/value")?),
                    xr::Binding::new(&touch[0], path("/user/hand/left/input/trigger/touch")?),
                    xr::Binding::new(&touch[1], path("/user/hand/right/input/trigger/touch")?),
                    xr::Binding::new(&stick_y[0], path("/user/hand/left/input/thumbstick/y")?),
                    xr::Binding::new(&stick_y[1], path("/user/hand/right/input/thumbstick/y")?),
                    xr::Binding::new(&menu, path("/user/hand/left/input/menu/click")?),
                ],
            )
            .map_err(err("suggest bindings"))?;
        session
            .attach_action_sets(&[&set])
            .map_err(err("attach action sets"))?;
        let space = |a: &xr::Action<xr::Posef>| {
            a.create_space(session, xr::Path::NULL, xr::Posef::IDENTITY)
                .map_err(err("aim space"))
        };
        let aim_space = [space(&aim[0])?, space(&aim[1])?];
        Ok(Self {
            set,
            right_grip,
            a,
            b,
            stick,
            left_grip,
            x,
            y,
            haptic,
            aim,
            aim_space,
            trigger,
            touch,
            stick_y,
            menu,
            y_hold: Default::default(),
        })
    }

    /// Syncs actions (only valid while the session is focused) and returns
    /// what was pressed since the previous call.
    pub fn poll(
        &self,
        session: &xr::Session<xr::OpenGlEs>,
        base: &xr::Space,
        time: xr::Time,
    ) -> Res<Input> {
        session
            .sync_actions(&[xr::ActiveActionSet::new(&self.set)])
            .map_err(err("sync actions"))?;
        let state = |a: &xr::Action<bool>| {
            a.state(session, xr::Path::NULL)
                .map_err(err("action state"))
        };
        let pressed = |a: &xr::Action<bool>| -> Res<bool> {
            let s = state(a)?;
            Ok(s.is_active && s.changed_since_last_sync && s.current_state)
        };
        let held = |a: &xr::Action<bool>| -> Res<bool> {
            let s = state(a)?;
            Ok(s.is_active && s.current_state)
        };
        let (right_held, left_held) = (held(&self.right_grip)?, held(&self.left_grip)?);
        let stick = pressed(&self.stick)?;
        // Remove fires once per hold, after REMOVE_HOLD.
        let remove = if left_held && held(&self.y)? {
            let (since, fired) = self.y_hold.get();
            let since = since.unwrap_or_else(std::time::Instant::now);
            let fire = !fired && since.elapsed() >= REMOVE_HOLD;
            self.y_hold.set((Some(since), fired || fire));
            fire
        } else {
            self.y_hold.set((None, false));
            false
        };
        let mut pointers = [Pointer::default(); 2];
        for (i, p) in pointers.iter_mut().enumerate() {
            p.trigger = held(&self.trigger[i])?;
            p.touch = held(&self.touch[i])?;
            p.grip = [left_held, right_held][i];
            let s = self.stick_y[i]
                .state(session, xr::Path::NULL)
                .map_err(err("stick state"))?;
            p.stick_y = if s.is_active { s.current_state } else { 0.0 };
            let active = self.aim[i]
                .is_active(session, xr::Path::NULL)
                .map_err(err("aim active"))?;
            if active {
                p.ray = ray(&self.aim_space[i], base, time);
            }
        }
        Ok(Input {
            pointers,
            toggle_panel: pressed(&self.menu)?,
            next_mode: right_held && pressed(&self.a)?,
            prev_mode: right_held && pressed(&self.b)?,
            recenter: !right_held && stick,
            toggle_passthrough: right_held && stick,
            add_monitor: left_held && pressed(&self.x)?,
            remove_monitor: remove,
        })
    }

    /// Short click on both controllers.
    pub fn buzz(&self, session: &xr::Session<xr::OpenGlEs>) -> Res<()> {
        self.haptic
            .apply_feedback(
                session,
                xr::Path::NULL,
                &xr::HapticVibration::new()
                    .amplitude(0.6)
                    .frequency(xr::FREQUENCY_UNSPECIFIED)
                    .duration(xr::Duration::from_nanos(50_000_000)),
            )
            .map_err(err("haptic"))
    }
}

/// Head position and horizontal look direction (yaw, radians; 0 = −Z,
/// positive = turning left). `None` while tracking isn't valid or when
/// looking straight up/down.
pub fn head_anchor(
    view: &xr::Space,
    base: &xr::Space,
    time: xr::Time,
) -> Option<crate::arc::Anchor> {
    let loc = view.locate(base, time).ok()?;
    let valid = xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID;
    if !loc.location_flags.contains(valid) {
        return None;
    }
    let f = rotate(loc.pose.orientation, [0.0, 0.0, -1.0]); // head forward
    if (f[0] * f[0] + f[2] * f[2]).sqrt() < 1e-3 {
        return None;
    }
    // Rotation about Y by `yaw` maps (0,0,-1) to (-sin yaw, 0, -cos yaw).
    Some(crate::arc::Anchor {
        position: loc.pose.position,
        yaw: (-f[0]).atan2(-f[2]),
    })
}

/// The aim pose as a ray: from the controller tip along its −Z.
fn ray(aim: &xr::Space, base: &xr::Space, time: xr::Time) -> Option<Ray> {
    let loc = aim.locate(base, time).ok()?;
    let valid = xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID;
    if !loc.location_flags.contains(valid) {
        return None;
    }
    let d = rotate(loc.pose.orientation, [0.0, 0.0, -1.0]);
    Some(Ray {
        origin: loc.pose.position,
        dir: xr::Vector3f {
            x: d[0],
            y: d[1],
            z: d[2],
        },
    })
}

/// Rotates `v` by unit quaternion `q`.
pub fn rotate(q: xr::Quaternionf, v: [f32; 3]) -> [f32; 3] {
    let u = [q.x, q.y, q.z];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let t = cross(u, v);
    let t = [t[0] + q.w * v[0], t[1] + q.w * v[1], t[2] + q.w * v[2]];
    let c = cross(u, t);
    [v[0] + 2.0 * c[0], v[1] + 2.0 * c[1], v[2] + 2.0 * c[2]]
}
