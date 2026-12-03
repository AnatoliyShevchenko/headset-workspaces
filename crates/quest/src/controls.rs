//! Right Touch controller input (OpenXR actions) and placing the monitor
//! in front of the user.
//!
//! - grip + A / grip + B: next / previous monitor mode preset (grip guards
//!   against accidental presses), confirmed by a short vibration;
//! - thumbstick click: recenter the monitor in front of you (TZ §7.3);
//! - grip + thumbstick click: toggle mixed reality (passthrough) / black void.

use openxr as xr;

pub struct Controls {
    set: xr::ActionSet,
    grip: xr::Action<bool>,
    a: xr::Action<bool>,
    b: xr::Action<bool>,
    stick: xr::Action<bool>,
    haptic: xr::Action<xr::Haptic>,
}

/// Button presses since the last poll.
#[derive(Debug, Default, Clone, Copy)]
pub struct Input {
    pub next_mode: bool,
    pub prev_mode: bool,
    pub recenter: bool,
    pub toggle_passthrough: bool,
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
        let grip = set
            .create_action::<bool>("grip", "Grip", &[])
            .map_err(err("grip action"))?;
        let a = set
            .create_action::<bool>("next_mode", "Next mode", &[])
            .map_err(err("A action"))?;
        let b = set
            .create_action::<bool>("prev_mode", "Previous mode", &[])
            .map_err(err("B action"))?;
        let stick = set
            .create_action::<bool>("recenter", "Recenter", &[])
            .map_err(err("stick action"))?;
        let haptic = set
            .create_action::<xr::Haptic>("haptic", "Haptic", &[])
            .map_err(err("haptic action"))?;

        let path = |p: &str| instance.string_to_path(p).map_err(err("string_to_path"));
        instance
            .suggest_interaction_profile_bindings(
                path("/interaction_profiles/oculus/touch_controller")?,
                &[
                    // a bool action on a float input: the runtime thresholds it
                    xr::Binding::new(&grip, path("/user/hand/right/input/squeeze/value")?),
                    xr::Binding::new(&a, path("/user/hand/right/input/a/click")?),
                    xr::Binding::new(&b, path("/user/hand/right/input/b/click")?),
                    xr::Binding::new(&stick, path("/user/hand/right/input/thumbstick/click")?),
                    xr::Binding::new(&haptic, path("/user/hand/right/output/haptic")?),
                ],
            )
            .map_err(err("suggest bindings"))?;
        session
            .attach_action_sets(&[&set])
            .map_err(err("attach action sets"))?;
        Ok(Self {
            set,
            grip,
            a,
            b,
            stick,
            haptic,
        })
    }

    /// Syncs actions (only valid while the session is focused) and returns
    /// what was pressed since the previous call.
    pub fn poll(&self, session: &xr::Session<xr::OpenGlEs>) -> Res<Input> {
        session
            .sync_actions(&[xr::ActiveActionSet::new(&self.set)])
            .map_err(err("sync actions"))?;
        let state = |a: &xr::Action<bool>| {
            a.state(session, xr::Path::NULL)
                .map_err(err("action state"))
        };
        let pressed =
            |s: &xr::ActionState<bool>| s.is_active && s.changed_since_last_sync && s.current_state;
        let grip = state(&self.grip)?;
        let held = grip.is_active && grip.current_state;
        let stick = pressed(&state(&self.stick)?);
        Ok(Input {
            next_mode: held && pressed(&state(&self.a)?),
            prev_mode: held && pressed(&state(&self.b)?),
            recenter: !held && stick,
            toggle_passthrough: held && stick,
        })
    }

    /// Short click on the right controller.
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

/// A pose `distance` metres in front of the head, at head height, upright
/// and facing the user (yaw only, so it doesn't tilt with the head).
/// `None` while tracking isn't valid.
pub fn in_front_of_head(
    view: &xr::Space,
    base: &xr::Space,
    time: xr::Time,
    distance: f32,
) -> Option<xr::Posef> {
    let loc = view.locate(base, time).ok()?;
    let valid = xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID;
    if !loc.location_flags.contains(valid) {
        return None;
    }
    let (q, p) = (loc.pose.orientation, loc.pose.position);
    let f = rotate(q, [0.0, 0.0, -1.0]); // head forward
    let len = (f[0] * f[0] + f[2] * f[2]).sqrt();
    if len < 1e-3 {
        return None; // looking straight up/down: no horizontal direction
    }
    let (dx, dz) = (f[0] / len, f[2] / len);
    // Rotation about Y by `yaw` maps (0,0,-1) to (-sin yaw, 0, -cos yaw).
    let yaw = (-dx).atan2(-dz);
    Some(xr::Posef {
        orientation: xr::Quaternionf {
            x: 0.0,
            y: (yaw / 2.0).sin(),
            z: 0.0,
            w: (yaw / 2.0).cos(),
        },
        position: xr::Vector3f {
            x: p.x + dx * distance,
            y: p.y,
            z: p.z + dz * distance,
        },
    })
}

/// Rotates `v` by unit quaternion `q`.
fn rotate(q: xr::Quaternionf, v: [f32; 3]) -> [f32; 3] {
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
