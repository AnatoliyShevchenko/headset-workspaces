use std::ffi::c_void;
use std::ptr;
use std::time::Duration;

use android_activity::{AndroidApp, MainEvent, PollEvent};
use khronos_egl as egl;
use log::{error, info, warn};
use openxr as xr;
use xr::sys::Handle as _;

/// Monitor modes cycled with grip + A/B: (width, height, scale ×1000).
/// 1440p at 4/3 lays out like 1080p, just with more pixels.
const PRESETS: [(u32, u32, u32); 4] = [
    (1920, 1080, 1000),
    (2560, 1440, 1000),
    (2560, 1440, 1250),
    (2560, 1440, 1333),
];

/// Test-pattern surface size when no server is configured; with a server
/// the size comes from its `Layout`.
const TEST_WIDTH: u32 = 1920;
const TEST_HEIGHT: u32 = 1080;

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_tag("headset-ws")
            .with_max_level(log::LevelFilter::Debug),
    );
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

    // With a server configured, the monitor's Surface is created once the
    // server says how big it is; MediaCodec then renders into it. Otherwise
    // a test pattern (a Surface has one producer at a time).
    let config_dir = app.external_data_path().ok_or("no external data path")?;
    let client_cfg = crate::config::Config::load(&config_dir).map_err(|e| format!("{e:#}"))?;
    info!(
        "layer filter {:?}, monitor {} m wide at {} m",
        client_cfg.filter, client_cfg.width, client_cfg.distance
    );
    let (quad_w, quad_dist) = (client_cfg.width, client_cfg.distance);
    let mut monitor: Option<Monitor> = None;
    let mut video = match client_cfg.server {
        Some(cfg) => {
            info!("streaming from {}", cfg.address);
            Some(crate::video::Video::start(cfg).map_err(|e| format!("{e:#}"))?)
        }
        None => {
            info!(
                "no {}/config: showing the test pattern",
                config_dir.display()
            );
            let m = Monitor::create(app, &instance, &session, TEST_WIDTH, TEST_HEIGHT)?;
            draw_test_pattern(&m.window)?;
            monitor = Some(m);
            None
        }
    };

    // Passthrough runs underneath the monitor; without it (no permission,
    // old runtime) we just stay in the black void.
    let passthrough = session
        .create_passthrough(xr::PassthroughFlagsFB::IS_RUNNING_AT_CREATION)
        .and_then(|pt| {
            let layer = session.create_passthrough_layer(
                &pt,
                xr::PassthroughFlagsFB::IS_RUNNING_AT_CREATION,
                xr::PassthroughLayerPurposeFB::RECONSTRUCTION,
            )?;
            Ok((pt, layer))
        })
        .inspect_err(|e| warn!("passthrough unavailable: {e:?}"))
        .ok();
    let mut mixed_reality = client_cfg.passthrough && passthrough.is_some();
    if let Some((_, layer)) = &passthrough
        && !mixed_reality
    {
        let _ = layer.pause();
    }
    info!("mixed reality {}", if mixed_reality { "on" } else { "off" });

    let controls = crate::controls::Controls::new(&instance, &session)?;
    let view_space = session
        .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
        .map_err(err("create VIEW space"))?;
    // Placed in front of the head on the first tracked frame, then on recenter.
    let mut monitor_pose: Option<xr::Posef> = None;
    let mut layout: Option<headset_workspaces_protocol::MonitorInfo> = None;

    // --- Main loop -------------------------------------------------------
    let mut events = xr::EventDataBuffer::new();
    let (mut running, mut focused, mut quit) = (false, false, false);
    let mut was_live = true;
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

        while let Some(ev) = instance
            .poll_event(&mut events)
            .map_err(err("poll event"))?
        {
            match ev {
                xr::Event::SessionStateChanged(s) => {
                    info!("session state {:?}", s.state());
                    focused = s.state() == xr::SessionState::FOCUSED;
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
        // A new Layout (at start or after a mode change): new Surface and
        // decoder if the size changed. The old decoder stops before the old
        // swapchain goes away.
        if let Some(v) = video.as_mut()
            && let Some(l) = v.layout()
        {
            if monitor
                .as_ref()
                .is_none_or(|m| (m.width, m.height) != (l.width, l.height))
            {
                let m = Monitor::create(app, &instance, &session, l.width, l.height)?;
                v.attach_decoder(m.window.clone(), l.width, l.height)
                    .map_err(|e| format!("{e:#}"))?;
                monitor = Some(m);
            }
            info!(
                "VR-1 is {}x{} scale {}",
                l.width,
                l.height,
                l.scale_milli as f32 / 1000.0
            );
            layout = Some(l);
        }
        if !running || quit {
            continue;
        }

        let state = frame_waiter.wait().map_err(err("wait frame"))?;
        frame_stream.begin().map_err(err("begin frame"))?;

        let input = if focused {
            controls.poll(&session)?
        } else {
            Default::default()
        };
        if (input.recenter || monitor_pose.is_none())
            && let Some(pose) = crate::controls::in_front_of_head(
                &view_space,
                &space,
                state.predicted_display_time,
                quad_dist,
            )
        {
            if input.recenter {
                info!("recenter");
            }
            monitor_pose = Some(pose);
        }
        if input.toggle_passthrough
            && let Some((_, layer)) = &passthrough
        {
            mixed_reality = !mixed_reality;
            let r = if mixed_reality {
                layer.resume()
            } else {
                layer.pause()
            };
            if let Err(e) = r {
                warn!("passthrough toggle: {e:?}");
            }
            info!("mixed reality {}", if mixed_reality { "on" } else { "off" });
            let _ = controls.buzz(&session);
        }
        if (input.next_mode || input.prev_mode)
            && let (Some(v), Some(l)) = (video.as_ref(), layout.as_ref())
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
            info!("mode preset {next}: {w}x{h} scale {}", s as f32 / 1000.0);
            v.set_mode(w, h, l.refresh_mhz, s);
            let _ = controls.buzz(&session);
        }
        // No frames for a while: hide the monitor instead of showing a
        // frozen last frame (test-pattern mode has no video and is static).
        let live = video.as_ref().is_none_or(|v| v.is_live());
        if live != was_live {
            info!(
                "stream {}",
                if live {
                    "live"
                } else {
                    "stalled: monitor hidden"
                }
            );
            was_live = live;
        }
        // Layers bottom-up: the room (mixed reality), then the monitor. In
        // VR mode the room is left out: black void, no projection layer.
        // (openxr 0.22 doesn't export the passthrough layer builder: raw struct.)
        let room = passthrough
            .as_ref()
            .filter(|_| mixed_reality && state.should_render)
            .map(|(_, layer)| xr::sys::CompositionLayerPassthroughFB {
                ty: xr::sys::CompositionLayerPassthroughFB::TYPE,
                next: ptr::null(),
                flags: xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA,
                space: xr::sys::Space::NULL,
                layer_handle: layer.as_raw(),
            });
        let mut layers: Vec<&xr::CompositionLayerBase<'_, xr::OpenGlEs>> = Vec::new();
        if let Some(room) = &room {
            // SAFETY: every composition layer starts with the base header and
            // CompositionLayerBase is repr(transparent) over it — the same
            // cast the crate's own Deref impls do; `room` outlives `end()`.
            layers
                .push(unsafe { &*(room as *const xr::sys::CompositionLayerPassthroughFB).cast() });
        }
        let Some(m) = monitor.as_ref().filter(|_| state.should_render && live) else {
            frame_stream
                .end(
                    state.predicted_display_time,
                    xr::EnvironmentBlendMode::OPAQUE,
                    &layers,
                )
                .map_err(err("end frame"))?;
            continue;
        };
        let quad = xr::CompositionLayerQuad::new()
            .space(&space)
            .eye_visibility(xr::EyeVisibility::BOTH)
            .sub_image(
                xr::SwapchainSubImage::new()
                    .swapchain(&m.swapchain)
                    .image_array_index(0)
                    .image_rect(xr::Rect2Di {
                        offset: xr::Offset2Di { x: 0, y: 0 },
                        extent: xr::Extent2Di {
                            width: m.width as i32,
                            height: m.height as i32,
                        },
                    }),
            )
            .pose(monitor_pose.unwrap_or(xr::Posef {
                orientation: xr::Quaternionf::IDENTITY,
                position: xr::Vector3f {
                    x: 0.0,
                    y: 0.0,
                    z: -quad_dist,
                },
            }))
            .size(xr::Extent2Df {
                width: quad_w,
                height: quad_w * m.height as f32 / m.width as f32,
            });
        let mut raw = quad.into_raw();
        raw.next = &settings as *const _ as *const c_void; // → flip
        // SAFETY: same struct, plus a `next` chain that outlives `end()`.
        let quad = unsafe { xr::CompositionLayerQuad::from_raw(raw) };
        layers.push(&quad);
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

/// One VR monitor: a Surface-backed swapchain and its window.
struct Monitor {
    swapchain: xr::Swapchain<xr::OpenGlEs>,
    window: ndk::native_window::NativeWindow,
    width: u32,
    height: u32,
}

impl Monitor {
    fn create(
        app: &AndroidApp,
        instance: &xr::Instance,
        session: &xr::Session<xr::OpenGlEs>,
        width: u32,
        height: u32,
    ) -> Res<Self> {
        let (swapchain, surface) = create_surface_swapchain(instance, session, width, height)?;
        let window =
            unsafe { ndk::native_window::NativeWindow::from_surface(jni_env(app)?, surface) }
                .ok_or("ANativeWindow_fromSurface failed")?;
        info!("monitor surface {width}x{height} created");
        Ok(Self {
            swapchain,
            window,
            width,
            height,
        })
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

/// Colour bars, a 1-px checkerboard (sharpness) and a frame (edges), drawn
/// with the CPU straight into the swapchain's Surface.
fn draw_test_pattern(window: &ndk::native_window::NativeWindow) -> Res<()> {
    use ndk::hardware_buffer_format::HardwareBufferFormat;
    window
        .set_buffers_geometry(
            TEST_WIDTH as i32,
            TEST_HEIGHT as i32,
            Some(HardwareBufferFormat::R8G8B8A8_UNORM),
        )
        .map_err(err("set_buffers_geometry"))?;
    let mut buf = window.lock(None).map_err(err("ANativeWindow_lock"))?;
    let (w, h, stride) = (buf.width(), buf.height(), buf.stride());
    let px = unsafe { std::slice::from_raw_parts_mut(buf.bits() as *mut [u8; 4], stride * h) };
    const BARS: [[u8; 3]; 8] = [
        [255, 255, 255],
        [255, 255, 0],
        [0, 255, 255],
        [0, 255, 0],
        [255, 0, 255],
        [255, 0, 0],
        [0, 0, 255],
        [32, 32, 32],
    ];
    for y in 0..h {
        for x in 0..w {
            let rgb = if x < 8 || y < 8 || x >= w - 8 || y >= h - 8 {
                [255, 128, 0] // frame: are the edges all visible?
            } else if y < h / 2 {
                BARS[x * BARS.len() / w]
            } else if x < w / 2 {
                // 1-px checkerboard: grey mush = blurry, crisp = sharp
                if (x + y) % 2 == 0 {
                    [255, 255, 255]
                } else {
                    [0, 0, 0]
                }
            } else {
                // 4-px checkerboard for comparison
                if (x / 4 + y / 4) % 2 == 0 {
                    [255, 255, 255]
                } else {
                    [0, 0, 0]
                }
            };
            px[y * stride + x] = [rgb[0], rgb[1], rgb[2], 255];
        }
    }
    drop(buf); // unlock and post
    if w != TEST_WIDTH as usize || h != TEST_HEIGHT as usize {
        warn!("surface buffer is {w}x{h}, expected {TEST_WIDTH}x{TEST_HEIGHT}");
    }
    info!("test pattern posted");
    Ok(())
}
