use std::ffi::c_void;
use std::ptr;
use std::time::Duration;

use android_activity::{AndroidApp, InputStatus, MainEvent, PollEvent};
use khronos_egl as egl;
use log::{debug, error, info, warn};
use openxr as xr;
use std::collections::BTreeMap;

use crate::arc::{self, Anchor, Panel};
use crate::panel::{self as ctl_panel, Action};
use crate::video::Target;
use headset_workspaces_protocol::{MonitorId, MonitorInfo};
use xr::sys::Handle as _;

/// Monitor modes cycled with grip + A/B: (width, height, scale ×1000).
/// 1440p at 4/3 lays out like 1080p, just with more pixels.
const PRESETS: [(u32, u32, u32); 4] = [
    (1920, 1080, 1000),
    (2560, 1440, 1000),
    (2560, 1440, 1250),
    (2560, 1440, 1333),
];

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    crate::filelog::init(app.external_data_path().as_deref());
    info!("start");
    if let Err(e) = run(&app) {
        error!("fatal: {e}");
    }
    info!("exit");
    // Otherwise the activity lingers without a native side.
    if let Err(e) = finish_activity(&app) {
        error!("finish activity: {e}");
    }
}

type Res<T> = Result<T, String>;

/// The desk zone from the controllers lying along the desk's front edge
/// (aim origins, LOCAL `space`); the direction to the middle monitor only
/// says which side is "away". Kept in `stage`.
fn mark_desk(
    pointers: &[crate::controls::Pointer; 2],
    placed: &[arc::Placed],
    space: &xr::Space,
    stage: Option<&xr::Space>,
    time: xr::Time,
) -> Option<crate::passthrough::Zone> {
    use crate::panel::{add, rot, sub};
    let a = pointers[0].ray?.origin;
    let b = pointers[1].ray?.origin;
    let stage = stage?;
    let local = space.locate(stage, time).ok()?;
    if !local.location_flags.contains(
        xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID,
    ) {
        return None;
    }
    let to_stage = |p: xr::Vector3f| add(local.pose.position, rot(local.pose.orientation, p));
    let mid = xr::Vector3f {
        x: (a.x + b.x) / 2.0,
        y: (a.y + b.y) / 2.0,
        z: (a.z + b.z) / 2.0,
    };
    let monitor = placed
        .iter()
        .find(|p| p.id == MonitorId(0))
        .or(placed.first())
        .map_or(
            xr::Vector3f {
                x: mid.x,
                y: mid.y,
                z: mid.z - 1.0,
            },
            |p| p.pose.position,
        );
    let forward = rot(local.pose.orientation, sub(monitor, mid));
    Some(crate::passthrough::Zone::from_edge(
        to_stage(a),
        to_stage(b),
        forward,
    ))
}

/// Where a keyboard / mouse event of the headset goes.
fn peripheral_out(
    o: crate::peripherals::Out,
    video: Option<&crate::video::Video>,
    panel: &mut ctl_panel::Panel,
) {
    use crate::peripherals::Out;
    match o {
        Out::Key { code, pressed } => {
            if let Some(v) = video {
                v.send_key(code, pressed)
            }
        }
        Out::Pointer(ev) => {
            if let Some(v) = video {
                v.send_pointer(ev)
            }
        }
        Out::MouseToPanel(on) => {
            info!(
                "mouse {}",
                if on {
                    "on the panel"
                } else {
                    "back on the desktop"
                }
            );
            panel.set_mouse(on);
        }
        Out::PanelMove(dx, dy) => panel.mouse_move(dx, dy),
        Out::PanelButton(p) => panel.mouse_button(p),
        Out::PanelScroll(px) => panel.mouse_scroll(px),
    }
}

fn err<E: std::fmt::Debug>(what: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{what}: {e:?}")
}

fn run(app: &AndroidApp) -> Res<()> {
    // --- OpenXR instance -------------------------------------------------
    // Loader init (XR_KHR_loader_init_android) needs the JavaVM + Activity.
    let platform = unsafe { xr::AndroidPlatformInfo::new(app.vm_as_ptr(), app.activity_as_ptr()) };
    let entry = unsafe { xr::Entry::load(&platform) }.map_err(err("load libopenxr_loader.so"))?;
    let mut exts = xr::ExtensionSet::default();
    exts.khr_android_create_instance = true;
    exts.khr_opengl_es_enable = true;
    exts.khr_android_surface_swapchain = true;
    // Surface content comes out upside down; the runtime flips it for us.
    exts.fb_composition_layer_image_layout = true;
    // Super-sampling / sharpening of quad layers by the compositor.
    exts.fb_composition_layer_settings = true;
    // Mixed reality: the room from the cameras behind the monitor.
    exts.fb_passthrough = true;
    // The desk window: passthrough projected onto our own rectangle.
    exts.fb_triangle_mesh = entry
        .enumerate_extensions()
        .is_ok_and(|e| e.fb_triangle_mesh);
    // Curved monitors: the runtime maps the picture onto a cylinder.
    exts.khr_composition_layer_cylinder = true;
    let instance = entry
        .create_instance(
            &xr::ApplicationInfo {
                application_name: "headset-workspaces",
                application_version: 1,
                engine_name: "headset-workspaces",
                engine_version: 1,
                api_version: xr::Version::new(1, 0, 0),
            },
            &exts,
            &[],
            &platform,
        )
        .map_err(err("create instance"))?;
    let props = instance.properties().map_err(err("instance properties"))?;
    info!("runtime: {} {}", props.runtime_name, props.runtime_version);
    let system = instance
        .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
        .map_err(err("get HMD system"))?;
    let _req = instance
        .graphics_requirements::<xr::OpenGlEs>(system)
        .map_err(err("GLES requirements"))?;

    // --- EGL: the session needs a graphics binding even though we draw nothing
    let egl = unsafe { egl::DynamicInstance::<egl::EGL1_4>::load_required() }
        .map_err(err("load libEGL"))?;
    let display = unsafe { egl.get_display(egl::DEFAULT_DISPLAY) }.ok_or("no EGL display")?;
    egl.initialize(display).map_err(err("eglInitialize"))?;
    const OPENGL_ES3_BIT: egl::Int = 0x0040;
    let config = egl
        .choose_first_config(
            display,
            &[
                egl::RED_SIZE,
                8,
                egl::GREEN_SIZE,
                8,
                egl::BLUE_SIZE,
                8,
                egl::ALPHA_SIZE,
                8,
                egl::RENDERABLE_TYPE,
                OPENGL_ES3_BIT,
                egl::SURFACE_TYPE,
                egl::PBUFFER_BIT,
                egl::NONE,
            ],
        )
        .map_err(err("eglChooseConfig"))?
        .ok_or("no EGL config")?;
    let context = egl
        .create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
        )
        .map_err(err("eglCreateContext"))?;
    let pbuffer = egl
        .create_pbuffer_surface(
            display,
            config,
            &[egl::WIDTH, 16, egl::HEIGHT, 16, egl::NONE],
        )
        .map_err(err("eglCreatePbufferSurface"))?;
    egl.make_current(display, Some(pbuffer), Some(pbuffer), Some(context))
        .map_err(err("eglMakeCurrent"))?;

    // --- Session, space, Surface-backed swapchain -------------------------
    let (session, mut frame_waiter, mut frame_stream) = unsafe {
        instance.create_session::<xr::OpenGlEs>(
            system,
            &xr::opengles::SessionCreateInfo::Android {
                display: display.as_ptr() as _,
                config: config.as_ptr() as _,
                context: context.as_ptr() as _,
            },
        )
    }
    .map_err(err("create session"))?;
    let space = session
        .create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)
        .map_err(err("create LOCAL space"))?;

    // With a server configured, each monitor's Surface is created once the
    // server says how big it is; MediaCodec then renders into it. Otherwise
    // a test pattern (a Surface has one producer at a time).
    let config_dir = app.external_data_path().ok_or("no external data path")?;
    let client_cfg = crate::config::Config::load(&config_dir).map_err(|e| format!("{e:#}"))?;
    info!(
        "layer filter {:?}, 1080p monitor {} m wide at {} m",
        client_cfg.filter, client_cfg.width, client_cfg.distance
    );
    let mut geometry = arc::Geometry {
        width_1080p: client_cfg.choice.width,
        distance: client_cfg.choice.distance,
        curve: client_cfg.choice.curve,
        gap: client_cfg.gap_deg.to_radians(),
    };
    let mut monitors: BTreeMap<MonitorId, Monitor> = BTreeMap::new();
    let mut choice = client_cfg.choice.clone();
    // Even without any server configured: the panel finds and pairs one.
    for s in &client_cfg.servers {
        info!("server {}: {}", s.name, s.addresses.join(" or "));
    }
    let target = Target {
        server: choice.server,
        route: choice.route,
        economy: choice.economy,
        connect: true,
    };
    let mut video = Some(
        crate::video::Video::start(
            client_cfg.servers.clone(),
            client_cfg.economy,
            target,
            config_dir.clone(),
        )
        .map_err(|e| format!("{e:#}"))?,
    );
    // A Bluetooth keyboard / mouse on the headset.
    let mut peripherals = crate::peripherals::Peripherals::default();
    // Finding servers on the LAN, pairing by PIN (panel).
    let mut pairing = crate::pairing::Pairing::default();
    if client_cfg.servers.is_empty() {
        info!("no server configured: looking for one");
        pairing.search();
        choice.panel_open = true;
    }

    // Passthrough runs underneath the monitors; without it (no permission,
    // old runtime) we stay in our own scenery. Also the desk window.
    let mut passthrough =
        crate::passthrough::Passthrough::new(&instance, &session, choice.passthrough)
            .inspect_err(|e| warn!("passthrough unavailable: {e}"))
            .ok();
    let mut mixed_reality = choice.passthrough && passthrough.is_some();
    // The floor the headset knows: the desk zone is kept relative to it.
    let stage = session
        .create_reference_space(xr::ReferenceSpaceType::STAGE, xr::Posef::IDENTITY)
        .inspect_err(|e| warn!("no STAGE space: {e:?} (no desk window)"))
        .ok();
    if let (Some(p), Some(st)) = (passthrough.as_mut(), stage.as_ref())
        && let Err(e) = p.set_desk(st, choice.desk)
    {
        warn!("desk window: {e}");
    }
    // Marking the desk: when the controllers are read.
    let mut desk_mark_at: Option<std::time::Instant> = None;
    let mut desk_failed = false;
    info!("mixed reality {}", if mixed_reality { "on" } else { "off" });

    let controls = crate::controls::Controls::new(&instance, &session)?;
    // The control panel draws with GL in our (current) EGL context.
    // Headset microphone: wanted (panel), capturing only while visible.
    let mut mic: Option<crate::mic::Mic> = None;
    let mut mic_wanted = false;
    let mut visible_now = false;
    let mut mic_checked = std::time::Instant::now();
    // The controller ray as a mouse on the monitors.
    let mut ray_mouse = crate::raymouse::RayMouse::default();
    let mut last_frame = std::time::Instant::now();
    // The system keyboard (Gboard…) as a desktop keyboard.
    let mut keyboard = jni_env(app)
        .and_then(|env| crate::text::Keyboard::new(app, env))
        .inspect_err(|e| warn!("system keyboard unavailable: {e}"))
        .ok();
    // Desktop sound: plays while wanted and visible.
    let mut speaker: Option<crate::speaker::Speaker> = None;
    // A failed start is retried, but not every frame.
    let mut speaker_tried: Option<std::time::Instant> = None;
    if choice.sound
        && let Some(v) = &video
    {
        v.set_sound(true);
    }
    let mut panel = ctl_panel::Panel::new(choice.panel_open, &session, |name| {
        egl.get_proc_address(name)
            .map_or(ptr::null(), |f| f as *const c_void)
    })?;
    // Sky and floor around the monitors when mixed reality is off.
    let mut scenery = crate::scenery::Scenery::new(panel.gl(), &instance, system, &session)
        .inspect_err(|e| warn!("scenery: {e} (black background)"))
        .ok();
    let view_space = session
        .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
        .map_err(err("create VIEW space"))?;
    // The arc is centred on the head at the first tracked frame, then on recenter.
    let mut anchor: Option<Anchor> = None;

    // --- Main loop -------------------------------------------------------
    let mut events = xr::EventDataBuffer::new();
    let (mut running, mut focused, mut quit) = (false, false, false);
    let mut live_count = usize::MAX;
    // The runtime samples Android Surfaces bottom-up (both CPU-drawn and
    // MediaCodec frames showed up flipped): flip at composition, no GPU work.
    let flip = xr::sys::CompositionLayerImageLayoutFB {
        ty: xr::sys::CompositionLayerImageLayoutFB::TYPE,
        next: ptr::null_mut(),
        flags: xr::sys::CompositionLayerImageLayoutFlagsFB::VERTICAL_FLIP,
    };
    // Filtering chosen in the config (default: quality super-sampling).
    let settings = xr::sys::CompositionLayerSettingsFB {
        ty: xr::sys::CompositionLayerSettingsFB::TYPE,
        next: &flip as *const _ as *const c_void,
        layer_flags: client_cfg.filter,
    };
    while !quit {
        let timeout = if running {
            Duration::ZERO
        } else {
            Duration::from_millis(100)
        };
        app.poll_events(Some(timeout), |e| {
            if let PollEvent::Main(MainEvent::Destroy) = e {
                quit = true;
            }
        });
        // Key events (the volume buttons, a Bluetooth keyboard) queue up for
        // us: hand them all back to the system, which then changes the
        // volume. Unread, they freeze the app ("not responding").
        if let Ok(mut events) = app.input_events_iter() {
            // A keyboard / mouse on the headset goes to the desktop; the
            // rest (volume buttons…) back to the system.
            while events.next(|e| match peripherals.translate(e) {
                Some(out) => {
                    for o in out {
                        peripheral_out(o, video.as_ref(), &mut panel);
                    }
                    InputStatus::Handled
                }
                None => InputStatus::Unhandled,
            }) {}
        }

        while let Some(ev) = instance
            .poll_event(&mut events)
            .map_err(err("poll event"))?
        {
            match ev {
                xr::Event::SessionStateChanged(s) => {
                    info!("session state {:?}", s.state());
                    focused = s.state() == xr::SessionState::FOCUSED;
                    // Stream only while the user can see us (TZ §7.5).
                    let visible = matches!(
                        s.state(),
                        xr::SessionState::VISIBLE | xr::SessionState::FOCUSED
                    );
                    if let Some(v) = &video {
                        v.set_active(visible);
                    }
                    visible_now = visible;
                    match s.state() {
                        xr::SessionState::READY => {
                            session
                                .begin(xr::ViewConfigurationType::PRIMARY_STEREO)
                                .map_err(err("begin session"))?;
                            running = true;
                        }
                        xr::SessionState::STOPPING => {
                            session.end().map_err(err("end session"))?;
                            running = false;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => quit = true,
                        _ => {}
                    }
                }
                xr::Event::InstanceLossPending(_) => quit = true,
                _ => {}
            }
        }
        // A new Layout (start, add/remove, mode change): Surfaces and
        // decoders follow it. A decoder stops before its swapchain goes.
        if let Some(v) = video.as_mut()
            && let Some(list) = v.layout()
        {
            let gone: Vec<MonitorId> = monitors
                .keys()
                .filter(|id| !list.iter().any(|m| m.id == **id))
                .copied()
                .collect();
            for id in gone {
                v.detach_decoder(id);
                monitors.remove(&id);
                info!("VR-{} removed", id.0 + 1);
            }
            for l in list {
                let resized = monitors
                    .get(&l.id)
                    .is_none_or(|m| (m.info.width, m.info.height) != (l.width, l.height));
                info!(
                    "VR-{} is {}x{} scale {} at x={}",
                    l.id.0 + 1,
                    l.width,
                    l.height,
                    l.scale_milli as f32 / 1000.0,
                    l.x
                );
                if resized {
                    let m = Monitor::create(app, &instance, &session, l.clone())?;
                    v.attach_decoder(l.id, m.window.clone(), l.width, l.height)
                        .map_err(|e| format!("{e:#}"))?;
                    monitors.insert(l.id, m); // drops the old swapchain after its decoder stopped
                } else if let Some(m) = monitors.get_mut(&l.id) {
                    m.info = l;
                }
            }
        }
        if !running || quit {
            continue;
        }

        let state = frame_waiter.wait().map_err(err("wait frame"))?;
        frame_stream.begin().map_err(err("begin frame"))?;

        let input = if focused {
            controls.poll(&session, &space, state.predicted_display_time)?
        } else {
            Default::default()
        };
        let head = crate::controls::head_anchor(&view_space, &space, state.predicted_display_time);
        if (input.recenter || anchor.is_none())
            && let Some(h) = head
        {
            if input.recenter {
                info!("recenter");
            }
            anchor = Some(h);
        }
        let placed = arc::arrange(
            anchor.unwrap_or(Anchor {
                position: xr::Vector3f::default(),
                yaw: 0.0,
            }),
            &monitors.values().map(Monitor::panel).collect::<Vec<_>>(),
            &geometry,
        );
        // Desk marking: the controllers lie along the desk's front edge.
        if desk_mark_at.is_some_and(|t| std::time::Instant::now() >= t) {
            desk_mark_at = None;
            let zone = mark_desk(
                &input.pointers,
                &placed,
                &space,
                stage.as_ref(),
                state.predicted_display_time,
            );
            desk_failed = zone.is_none();
            match zone {
                Some(z) => {
                    choice.desk = Some(z);
                    if let (Some(p), Some(st)) = (passthrough.as_mut(), stage.as_ref())
                        && let Err(e) = p.set_desk(st, Some(z))
                    {
                        warn!("desk window: {e}");
                    }
                    save_choice(&config_dir, video.as_ref(), &choice);
                }
                None => warn!("desk: both controllers must be tracked"),
            }
            let _ = controls.buzz(&session);
        }
        // Per-monitor actions apply to the one you look at.
        let looked_at = head
            .and_then(|h| arc::looked_at(&placed, h.yaw))
            .unwrap_or(MonitorId(0));

        // Control panel under the monitors.
        let panel_at = ctl_panel::Panel::place(
            anchor.unwrap_or(Anchor {
                position: xr::Vector3f::default(),
                yaw: 0.0,
            }),
            geometry.distance,
            placed.iter().map(|p| p.size.height).fold(0.5, f32::max),
        );
        let (target, status) = match &video {
            Some(v) => (v.target(), v.status()),
            None => (
                Target {
                    server: 0,
                    route: None,
                    economy: choice.economy,
                    connect: false,
                },
                Default::default(),
            ),
        };
        // A pairing just finished: keep the server, trust its certificate,
        // switch to it.
        if let Some((paired, found)) = pairing.take_paired()
            && let Some(v) = &video
        {
            let server = crate::config::Server {
                name: paired.name.clone(),
                addresses: pairing_addresses(&paired, &found),
                token: paired.token.clone(),
                paired: true,
            };
            info!(
                "paired with {}: {}",
                server.name,
                server.addresses.join(", ")
            );
            let index = v.add_server(server, paired.fingerprint);
            let target = Target {
                server: index,
                route: None,
                connect: true,
                ..v.target()
            };
            v.set_target(target);
            choice.server = index;
            choice.route = None;
            save_choice(&config_dir, video.as_ref(), &choice);
            let _ = controls.buzz(&session);
        }
        let servers_now = video.as_ref().map_or_else(Vec::new, |v| v.servers());
        let model = ctl_panel::Model {
            servers: &servers_now,
            pairing: pairing.view(),
            target: &target,
            status: &status,
            monitors: monitors.values().map(|m| &m.info).collect(),
            passthrough: passthrough.as_ref().map(|_| mixed_reality),
            desk: passthrough
                .as_ref()
                .filter(|p| p.has_desk_window() && stage.is_some())
                .map(|_| ctl_panel::DeskView {
                    marked: choice.desk.is_some(),
                    countdown: desk_mark_at.map(|t| {
                        t.saturating_duration_since(std::time::Instant::now())
                            .as_secs() as u32
                            + 1
                    }),
                    failed: desk_failed,
                }),
            width: geometry.width_1080p,
            distance: geometry.distance,
            curve: geometry.curve,
            mic: (mic_wanted, mic.is_some()),
            sound: (choice.sound, speaker.is_some()),
        };
        if input.toggle_panel {
            panel.set_open(!panel.is_open());
            choice.panel_open = panel.is_open();
            save_choice(&config_dir, video.as_ref(), &choice);
            let _ = controls.buzz(&session);
        }
        let (actions, beam) = if state.should_render {
            panel.update(panel_at, &input.pointers, &model)?
        } else {
            Default::default()
        };
        drop(model);
        // The ray as a mouse where it doesn't point at the panel.
        let dt = last_frame.elapsed().as_secs_f32().min(0.1);
        last_frame = std::time::Instant::now();
        let panel_t = [0, 1].map(|h| {
            input.pointers[h]
                .ray
                .and_then(|r| panel.hit_distance(panel_at, r))
        });
        let (mouse_events, mouse_beam) = if state.should_render {
            ray_mouse.update(&input.pointers, &placed, geometry.curve, panel_t, dt)
        } else {
            Default::default()
        };
        if let Some(v) = &video {
            for ev in mouse_events {
                v.send_pointer(ev);
            }
        }
        let mouse_beam = mouse_beam.and_then(|(r, t)| ctl_panel::beam(r, t));
        let mut toggle_passthrough = input.toggle_passthrough;
        let mut recenter = false;
        let mut set_mode = None;
        let (mut add_monitor, mut remove_monitor) = (input.add_monitor, None);
        for a in actions {
            info!("panel: {a:?}");
            let _ = controls.buzz(&session);
            match a {
                Action::SetTarget(t) => {
                    if let Some(v) = &video {
                        v.set_target(t.clone());
                    }
                    (choice.server, choice.route, choice.economy) = (t.server, t.route, t.economy);
                    save_choice(&config_dir, video.as_ref(), &choice);
                }
                Action::SetMode {
                    id,
                    width,
                    height,
                    scale_milli,
                } => set_mode = Some((id, width, height, scale_milli)),
                Action::AddMonitor => add_monitor = true,
                Action::RemoveMonitor(id) => remove_monitor = Some(id),
                Action::MoveMonitor(id, left) => {
                    if let Some(v) = &video {
                        v.move_monitor(id, left);
                    }
                }
                Action::SetPassthrough(on) => toggle_passthrough |= on != mixed_reality,
                Action::Recenter => recenter = true,
                Action::MarkDesk => {
                    desk_mark_at = Some(std::time::Instant::now() + Duration::from_secs(3));
                    desk_failed = false;
                }
                Action::ClearDesk => {
                    choice.desk = None;
                    if let (Some(p), Some(st)) = (passthrough.as_mut(), stage.as_ref()) {
                        let _ = p.set_desk(st, None);
                    }
                    save_choice(&config_dir, video.as_ref(), &choice);
                }
                Action::Discover => pairing.search(),
                Action::PairWith(found) => pairing.pair(found),
                Action::SubmitPin(pin) => pairing.submit_pin(pin),
                Action::ClosePairing => pairing.cancel(),
                Action::TrustNewCertificate => {
                    if let Some(v) = &video {
                        v.trust_new_certificate();
                    }
                }
                Action::ShowKeyboard => {
                    if let Some(k) = keyboard.as_mut()
                        && let Ok(env) = jni_env(app)
                    {
                        let show = !k.is_shown(env);
                        info!("system keyboard {}", if show { "on" } else { "off" });
                        k.set_shown(app, env, show);
                    }
                }
                Action::SetSound(on) => {
                    choice.sound = on;
                    if let Some(v) = &video {
                        v.set_sound(on);
                    }
                    save_choice(&config_dir, video.as_ref(), &choice);
                }
                Action::SetMic(on) => {
                    mic_wanted = on;
                    if let Some(v) = &video {
                        v.set_mic(on);
                    }
                    if on {
                        // Asks for the permission if needed (system dialog).
                        match jni_env(app)
                            .and_then(|env| crate::mic::has_permission(app, env, true))
                        {
                            Ok(_) => {}
                            Err(e) => warn!("mic permission: {e}"),
                        }
                        mic_checked = std::time::Instant::now();
                    } else {
                        mic = None;
                    }
                }
                Action::SetOpen(open) => {
                    choice.panel_open = open;
                    save_choice(&config_dir, video.as_ref(), &choice);
                }
                Action::SetDistance(d) => {
                    geometry.distance = d;
                    choice.distance = d;
                    save_choice(&config_dir, video.as_ref(), &choice);
                }
                Action::SetCurve(r) => {
                    geometry.curve = r;
                    choice.curve = r;
                    save_choice(&config_dir, video.as_ref(), &choice);
                }
                Action::SetWidth(w) => {
                    geometry.width_1080p = w;
                    choice.width = w;
                    save_choice(&config_dir, video.as_ref(), &choice);
                }
            }
        }
        if !(choice.sound && visible_now) {
            speaker = None;
        } else if speaker.is_none()
            && let Some(v) = &video
            && speaker_tried.is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            speaker_tried = Some(std::time::Instant::now());
            match crate::speaker::Speaker::start(v.jitter()) {
                Ok(s) => speaker = Some(s),
                Err(e) => warn!("{e} (retrying in 2 s)"),
            }
        }
        // Physical keys that went to the text field (Gboard open).
        if let Some(k) = &keyboard {
            for (code, pressed) in k.poll_keys() {
                for o in peripherals.key(code as i32, pressed) {
                    peripheral_out(o, video.as_ref(), &mut panel);
                }
            }
        }
        if let Some(k) = keyboard.as_mut() {
            let ops = k.poll();
            if !ops.is_empty() {
                debug!("type {ops:?}");
                if let Some(v) = &video {
                    v.send_text(ops);
                }
            }
        }
        // Capture only while wanted and visible (the system shows the mic
        // indicator); once the permission is there.
        if !(mic_wanted && visible_now) {
            mic = None;
        } else if mic.is_none()
            && let Some(v) = &video
            && mic_checked.elapsed() >= Duration::from_secs(1)
        {
            mic_checked = std::time::Instant::now();
            let granted = jni_env(app)
                .and_then(|env| crate::mic::has_permission(app, env, false))
                .unwrap_or(false);
            if granted {
                match crate::mic::Mic::start(v.mic_sender()) {
                    Ok(m) => mic = Some(m),
                    Err(e) => warn!("{e}"),
                }
            }
        }
        if recenter && let Some(h) = head {
            info!("recenter (panel)");
            anchor = Some(h);
        }

        if toggle_passthrough && let Some(p) = passthrough.as_mut() {
            mixed_reality = !mixed_reality;
            if let Err(e) = p.set_room(mixed_reality) {
                warn!("{e}");
            }
            info!("mixed reality {}", if mixed_reality { "on" } else { "off" });
            let _ = controls.buzz(&session);
            choice.passthrough = mixed_reality;
            save_choice(&config_dir, video.as_ref(), &choice);
        }
        if let Some(v) = video.as_ref() {
            let target = monitors.get(&looked_at).map(|m| &m.info);
            if (input.next_mode || input.prev_mode)
                && let Some(l) = target
            {
                let n = PRESETS.len();
                let current = PRESETS.iter().position(|&(w, h, s)| {
                    (w, h) == (l.width, l.height) && s.abs_diff(l.scale_milli) <= 5
                });
                let next = match (current, input.next_mode) {
                    (Some(i), true) => (i + 1) % n,
                    (Some(i), false) => (i + n - 1) % n,
                    (None, _) => 0,
                };
                let (w, h, s) = PRESETS[next];
                info!(
                    "VR-{} preset {next}: {w}x{h} scale {}",
                    l.id.0 + 1,
                    s as f32 / 1000.0
                );
                v.set_mode(l.id, w, h, l.refresh_mhz, s);
                let _ = controls.buzz(&session);
            }
            if let Some((id, w, h, s)) = set_mode
                && let Some(m) = monitors.get(&id)
            {
                v.set_mode(id, w, h, m.info.refresh_mhz, s);
            }
            if let Some(id) = remove_monitor
                && id != MonitorId(0)
                && monitors.contains_key(&id)
            {
                info!("remove VR-{} (panel)", id.0 + 1);
                v.remove_monitor(id);
            }
            if add_monitor {
                // Same mode as the one you look at.
                let l = target.or_else(|| monitors.values().next().map(|m| &m.info));
                let (w, h, r, s) = l.map_or((1920, 1080, 60_000, 1000), |l| {
                    (l.width, l.height, l.refresh_mhz, l.scale_milli)
                });
                info!("add monitor {w}x{h} scale {}", s as f32 / 1000.0);
                v.add_monitor(w, h, r, s);
                let _ = controls.buzz(&session);
            }
            if input.remove_monitor
                && looked_at != MonitorId(0)
                && monitors.contains_key(&looked_at)
            {
                info!("remove VR-{}", looked_at.0 + 1);
                v.remove_monitor(looked_at);
                let _ = controls.buzz(&session);
            }
        }

        // A monitor without frames for a while is hidden instead of showing
        // a frozen last frame (test-pattern mode has no video and is static).
        let live = |id: MonitorId| video.as_ref().is_none_or(|v| v.is_live(id));
        let now_live = placed.iter().filter(|p| live(p.id)).count();
        if now_live != live_count {
            info!("{now_live} of {} monitors live", placed.len());
            live_count = now_live;
        }

        // Layers bottom-up: the room (mixed reality) or the scenery (VR
        // mode), then the monitors.
        let scenery_views = scenery
            .as_mut()
            .filter(|_| !mixed_reality && state.should_render)
            .and_then(|s| {
                s.render(&session, &space, state.predicted_display_time)
                    .inspect_err(|e| warn!("scenery: {e}"))
                    .ok()
                    .flatten()
            });
        let projection_views: Vec<xr::CompositionLayerProjectionView<'_, xr::OpenGlEs>> =
            match (&scenery, scenery_views) {
                (Some(s), Some(views)) => views
                    .iter()
                    .enumerate()
                    .map(|(e, v)| {
                        xr::CompositionLayerProjectionView::new()
                            .pose(v.pose)
                            .fov(v.fov)
                            .sub_image(s.sub_image(e))
                    })
                    .collect(),
                _ => Vec::new(),
            };
        let projection = (!projection_views.is_empty()).then(|| {
            xr::CompositionLayerProjection::new()
                .space(&space)
                .views(&projection_views)
        });
        // (openxr 0.22 doesn't export the passthrough layer builder: raw struct.)
        let room = passthrough
            .as_ref()
            .filter(|_| mixed_reality && state.should_render)
            .and_then(|p| p.room_layer());
        let desk = passthrough
            .as_ref()
            .filter(|_| !mixed_reality && state.should_render)
            .and_then(|p| p.desk_layer());
        let visible: Vec<(&arc::Placed, &Monitor)> = placed
            .iter()
            .filter(|p| state.should_render && live(p.id))
            .filter_map(|p| Some((p, monitors.get(&p.id)?)))
            .collect();
        let curve = geometry.curve;
        // Flat panels: quads.
        let quads: Vec<xr::CompositionLayerQuad<'_, xr::OpenGlEs>> = visible
            .iter()
            .filter(|_| curve <= 0.0)
            .map(|(p, m)| {
                let quad = xr::CompositionLayerQuad::new()
                    .space(&space)
                    .eye_visibility(xr::EyeVisibility::BOTH)
                    .sub_image(m.sub_image())
                    .pose(p.pose)
                    .size(p.size);
                let mut raw = quad.into_raw();
                raw.next = &settings as *const _ as *const c_void; // → flip
                // SAFETY: same struct, plus a `next` chain that outlives `end()`.
                unsafe { xr::CompositionLayerQuad::from_raw(raw) }
            })
            .collect();
        // Curved panels: a slice of a cylinder of radius `curve` whose axis
        // sits `curve` behind the panel centre, so the centre stays where a
        // flat panel would be.
        let cylinders: Vec<xr::CompositionLayerCylinderKHR<'_, xr::OpenGlEs>> = visible
            .iter()
            .filter(|_| curve > 0.0)
            .map(|(p, m)| {
                let c = p.pose.position;
                let axis = xr::Vector3f {
                    x: c.x + p.yaw.sin() * curve,
                    y: c.y,
                    z: c.z + p.yaw.cos() * curve,
                };
                let cyl = xr::CompositionLayerCylinderKHR::new()
                    .space(&space)
                    .eye_visibility(xr::EyeVisibility::BOTH)
                    .sub_image(m.sub_image())
                    .pose(xr::Posef {
                        orientation: p.pose.orientation,
                        position: axis,
                    })
                    .radius(curve)
                    .central_angle(p.size.width / curve)
                    .aspect_ratio(p.size.width / p.size.height);
                let mut raw = cyl.into_raw();
                raw.next = &settings as *const _ as *const c_void; // → flip
                // SAFETY: same struct, plus a `next` chain that outlives `end()`.
                unsafe { xr::CompositionLayerCylinderKHR::from_raw(raw) }
            })
            .collect();
        let mut layers: Vec<&xr::CompositionLayerBase<'_, xr::OpenGlEs>> = Vec::new();
        layers.extend(projection.iter().map(|p| &**p));
        if let Some(desk) = &desk {
            // SAFETY: as for `room` below.
            layers
                .push(unsafe { &*(desk as *const xr::sys::CompositionLayerPassthroughFB).cast() });
        }
        if let Some(room) = &room {
            // SAFETY: every composition layer starts with the base header and
            // CompositionLayerBase is repr(transparent) over it — the same
            // cast the crate's own Deref impls do; `room` outlives `end()`.
            layers
                .push(unsafe { &*(room as *const xr::sys::CompositionLayerPassthroughFB).cast() });
        }
        layers.extend(quads.iter().map(|q| &**q));
        layers.extend(cylinders.iter().map(|c| &**c));
        // The panel in front of the monitors, the beam on top of it.
        let panel_layer = panel
            .layer(panel_at, &space)
            .filter(|_| state.should_render);
        let beam_layer = beam
            .filter(|_| state.should_render)
            .map(|b| panel.beam_layer(b, &space));
        layers.extend(panel_layer.iter().map(|l| &**l));
        layers.extend(beam_layer.iter().map(|l| &**l));
        let mouse_beam_layer = mouse_beam
            .filter(|_| state.should_render)
            .map(|b| panel.beam_layer(b, &space));
        layers.extend(mouse_beam_layer.iter().map(|l| &**l));
        frame_stream
            .end(
                state.predicted_display_time,
                xr::EnvironmentBlendMode::OPAQUE,
                &layers,
            )
            .map_err(err("end frame"))?;
    }
    Ok(())
}

/// A paired server's routes: the address it answered discovery on first,
/// then its Tailscale addresses (for outside home), then the rest.
fn pairing_addresses(
    paired: &headset_workspaces_transport::pair::Paired,
    found: &headset_workspaces_transport::pair::Found,
) -> Vec<String> {
    let port = found.addr.port();
    let with_port = |ip: &str| {
        if port == headset_workspaces_protocol::DEFAULT_PORT {
            ip.to_owned()
        } else {
            format!("{ip}:{port}")
        }
    };
    let first = found.addr.ip().to_string();
    let mut rest: Vec<&String> = paired.addresses.iter().filter(|a| **a != first).collect();
    let tailscale = |a: &str| {
        a.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| crate::config::route_kind(ip) == crate::config::RouteKind::Tailscale)
    };
    rest.sort_by_key(|a| !tailscale(a)); // Tailscale first among the rest
    std::iter::once(with_port(&first))
        .chain(rest.into_iter().map(|a| with_port(a)))
        .collect()
}

/// Remembers the panel's choice across restarts (errors only logged).
fn save_choice(
    dir: &std::path::Path,
    video: Option<&crate::video::Video>,
    choice: &crate::config::Choice,
) {
    let servers = video.map_or_else(Vec::new, |v| v.servers());
    if let Err(e) = crate::config::save_choice(dir, &servers, choice) {
        warn!("saving panel choice: {e:#}");
    }
}

/// One VR monitor: a Surface-backed swapchain, its window and what the
/// server says about it.
struct Monitor {
    swapchain: xr::Swapchain<xr::OpenGlEs>,
    window: ndk::native_window::NativeWindow,
    info: MonitorInfo,
}

impl Monitor {
    fn create(
        app: &AndroidApp,
        instance: &xr::Instance,
        session: &xr::Session<xr::OpenGlEs>,
        info: MonitorInfo,
    ) -> Res<Self> {
        let (swapchain, surface) =
            create_surface_swapchain(instance, session, info.width, info.height)?;
        let window =
            unsafe { ndk::native_window::NativeWindow::from_surface(jni_env(app)?, surface) }
                .ok_or("ANativeWindow_fromSurface failed")?;
        info!(
            "VR-{} surface {}x{} created",
            info.id.0 + 1,
            info.width,
            info.height
        );
        Ok(Self {
            swapchain,
            window,
            info,
        })
    }

    /// The whole Surface as a layer's image.
    fn sub_image(&self) -> xr::SwapchainSubImage<'_, xr::OpenGlEs> {
        xr::SwapchainSubImage::new()
            .swapchain(&self.swapchain)
            .image_array_index(0)
            .image_rect(xr::Rect2Di {
                offset: xr::Offset2Di { x: 0, y: 0 },
                extent: xr::Extent2Di {
                    width: self.info.width as i32,
                    height: self.info.height as i32,
                },
            })
    }

    fn panel(&self) -> Panel {
        let i = &self.info;
        Panel {
            id: i.id,
            layout_x: i.x,
            logical_width: i.width as f32 * 1000.0 / i.scale_milli.max(1) as f32,
            aspect: i.height as f32 / i.width as f32,
        }
    }
}

/// `xrCreateSwapchainAndroidSurfaceKHR`: the runtime composites whatever is
/// queued to the returned `android.view.Surface` (no GL rendering by us).
fn create_surface_swapchain(
    instance: &xr::Instance,
    session: &xr::Session<xr::OpenGlEs>,
    width: u32,
    height: u32,
) -> Res<(xr::Swapchain<xr::OpenGlEs>, jni_sys::jobject)> {
    let ext = instance
        .exts()
        .khr_android_surface_swapchain
        .as_ref()
        .ok_or("XR_KHR_android_surface_swapchain not enabled")?;
    // Meta's runtime (v210) accepts only zeros here: any format, usage flag
    // or count of 1 fails with ERROR_VALIDATION_FAILURE ("info format
    // validation failure"). The producer (CPU / MediaCodec) decides the
    // real buffer format; only width/height matter.
    let info = xr::sys::SwapchainCreateInfo {
        ty: xr::sys::SwapchainCreateInfo::TYPE,
        next: ptr::null(),
        create_flags: xr::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::EMPTY,
        format: 0,
        sample_count: 0,
        width,
        height,
        face_count: 0,
        array_size: 0,
        mip_count: 0,
    };
    let mut handle = xr::sys::Swapchain::NULL;
    let mut surface: xr::sys::platform::jobject = ptr::null_mut();
    let r = unsafe {
        (ext.create_swapchain_android_surface)(session.as_raw(), &info, &mut handle, &mut surface)
    };
    if r != xr::sys::Result::SUCCESS {
        return Err(format!("xrCreateSwapchainAndroidSurfaceKHR: {r:?}"));
    }
    let swapchain = unsafe { xr::Swapchain::from_raw(session.clone(), handle) };
    Ok((swapchain, surface as jni_sys::jobject))
}

/// `Activity.finish()` via JNI.
fn finish_activity(app: &AndroidApp) -> Res<()> {
    let env = jni_env(app)?;
    let activity = app.activity_as_ptr() as jni_sys::jobject;
    unsafe {
        let f = &**env;
        let class = (f.GetObjectClass.unwrap())(env, activity);
        let method = (f.GetMethodID.unwrap())(env, class, c"finish".as_ptr(), c"()V".as_ptr());
        if method.is_null() {
            return Err("Activity.finish not found".into());
        }
        (f.CallVoidMethodA.unwrap())(env, activity, method, ptr::null());
    }
    Ok(())
}

/// JNIEnv for the current thread (attaching it if needed).
fn jni_env(app: &AndroidApp) -> Res<*mut jni_sys::JNIEnv> {
    let vm = app.vm_as_ptr() as *mut jni_sys::JavaVM;
    let mut env: *mut c_void = ptr::null_mut();
    unsafe {
        let iface = &**vm;
        if (iface.GetEnv.unwrap())(vm, &mut env, jni_sys::JNI_VERSION_1_6) != jni_sys::JNI_OK {
            let r = (iface.AttachCurrentThread.unwrap())(vm, &mut env, ptr::null_mut());
            if r != jni_sys::JNI_OK {
                return Err(format!("AttachCurrentThread: {r}"));
            }
        }
    }
    Ok(env as *mut jni_sys::JNIEnv)
}
