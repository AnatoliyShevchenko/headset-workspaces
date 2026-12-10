//! Control panel under the monitors: which server and route to stream
//! from, economy, monitor modes, add/remove, mixed reality, recenter.
//!
//! Click the status line to fold it into just that line (a strip with the
//! connection overlay) and the strip to unfold it again; ≡ on the left
//! controller does the same.
//!
//! Drawn with egui into a GL swapchain (only when something changed) and
//! shown as a quad layer, tilted towards the user. Pointing: a controller's
//! aim ray, trigger = click; a beam (a thin quad) shows the ray while it
//! hits the panel.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Instant;

use egui::{Color32, Pos2, RichText, Vec2};
use glow::HasContext as _;
use headset_workspaces_protocol::{MonitorId, MonitorInfo};
use openxr as xr;

use crate::arc::Anchor;

/// Panel points per mouse pixel.
const MOUSE_SPEED: f32 = 0.6;

/// The physical mouse on the panel.
struct PanelMouse {
    pos: Pos2,
    pressed: bool,
    /// Wheel since the last frame (points).
    scroll: f32,
}

/// How far back the press position is taken from (the trigger's jerk).
const PRESS_LOOKBACK: std::time::Duration = std::time::Duration::from_millis(80);
/// How far (points) the ray may wander during a press and still click.
const PRESS_SLOP: f32 = 24.0;
use crate::config::{EconomyMode, RouteKind, Server, route_kind};
use crate::controls::{Pointer, Ray};
use crate::pairing::PairView;
use crate::video::{Status, Target};
use headset_workspaces_transport::pair::Found;

/// Panel size in metres and in pixels; egui works in points of
/// `PIXELS_PER_POINT` pixels.
const WIDTH_M: f32 = 0.96;
const HEIGHT_M: f32 = 0.62;
const WIDTH_PX: u32 = 1536;
const HEIGHT_PX: u32 = 992;
const PIXELS_PER_POINT: f32 = 2.0;
/// Below the monitors, a bit closer than them, facing the eyes.
const GAP_BELOW_M: f32 = 0.04;
const CLOSER: f32 = 0.8;
/// Height of the folded panel (the status strip), pixels.
const STRIP_H_PX: u32 = 72;
/// Whether `imageRect` counts rows from the bottom of a GL image (GL's
/// convention; egui's top row is the image's last row).
const RECT_FROM_BOTTOM: bool = true;
/// Beam thickness, metres.
const BEAM_WIDTH_M: f32 = 0.004;

/// `GL_SRGB8_ALPHA8`, `GL_RGBA8`, `GL_FRAMEBUFFER_SRGB_EXT`.
const GL_SRGB8_ALPHA8: i64 = 0x8C43;
const GL_RGBA8: i64 = 0x8058;
const GL_FRAMEBUFFER_SRGB_EXT: u32 = 0x8DB9;

/// Monitor modes offered on the panel: (label, width, height, scale ×1000).
pub const MODES: [(&str, u32, u32, u32); 4] = [
    ("1080p", 1920, 1080, 1000),
    ("1440p", 2560, 1440, 1000),
    ("1440p ×1.25", 2560, 1440, 1250),
    ("1440p ×1.33", 2560, 1440, 1333),
];

/// What the user asked for on the panel.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    SetTarget(Target),
    SetMode {
        id: MonitorId,
        width: u32,
        height: u32,
        scale_milli: u32,
    },
    AddMonitor,
    RemoveMonitor(MonitorId),
    /// Move a monitor one place left (true) / right among the others.
    MoveMonitor(MonitorId, bool),
    SetPassthrough(bool),
    Recenter,
    /// Read the controllers lying on the desk in 3 s: the desk window.
    MarkDesk,
    /// No desk window.
    ClearDesk,
    /// New width of a 1080p monitor, metres.
    SetWidth(f32),
    /// New curvature radius, metres; 0 = flat.
    SetCurve(f32),
    /// New distance to the monitors, metres.
    SetDistance(f32),
    /// The panel was opened / hidden.
    SetOpen(bool),
    /// Headset microphone on / off.
    SetMic(bool),
    /// Desktop sound in the headset on / off.
    SetSound(bool),
    /// Show the system keyboard (text to the desktop).
    ShowKeyboard,
    /// The server's certificate changed and the user trusts the new one.
    TrustNewCertificate,
    /// Look for servers on the LAN.
    Discover,
    PairWith(Found),
    SubmitPin(String),
    ClosePairing,
}

/// Distance steps and limits, metres.
const DISTANCE_STEP: f32 = 0.1;
const DISTANCE_MIN: f32 = 0.8;
const DISTANCE_MAX: f32 = 3.0;

/// Curvature presets: (label, radius in metres; 0 = flat).
const CURVES: [(&str, f32); 4] = [
    ("Плоский", 0.0),
    ("Слабый", 3.0),
    ("Средний", 2.0),
    ("Сильный", 1.4),
];

/// Monitor size steps and limits (width of a 1080p monitor, metres).
const WIDTH_STEP: f32 = 0.1;
const WIDTH_MIN: f32 = 0.8;
const WIDTH_MAX: f32 = 3.0;

/// What the panel shows.
/// The desk window, for the panel.
#[derive(Debug, Clone, Copy)]
pub struct DeskView {
    pub marked: bool,
    /// Seconds until the controllers are read.
    pub countdown: Option<u32>,
    /// The last marking didn't see both controllers.
    pub failed: bool,
}

pub struct Model<'a> {
    pub servers: &'a [Server],
    /// Searching / pairing in progress (replaces the controls).
    pub pairing: Option<PairView>,
    pub target: &'a Target,
    pub status: &'a Status,
    pub monitors: Vec<&'a MonitorInfo>,
    /// Passthrough is available / on.
    pub passthrough: Option<bool>,
    /// The desk window (None: can't be shown here).
    pub desk: Option<DeskView>,
    /// Width of a 1080p monitor, metres.
    pub width: f32,
    /// Distance to the monitors, metres.
    pub distance: f32,
    /// Curvature radius, metres; 0 = flat.
    pub curve: f32,
    /// Microphone: wanted / actually capturing.
    pub mic: (bool, bool),
    /// Desktop sound: wanted / actually playing.
    pub sound: (bool, bool),
}

type Res<T> = Result<T, String>;

fn err<E: std::fmt::Debug>(what: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{what}: {e:?}")
}

pub struct Panel {
    gl: Arc<glow::Context>,
    painter: egui_glow::Painter,
    ctx: egui::Context,
    swapchain: xr::Swapchain<xr::OpenGlEs>,
    images: Vec<u32>,
    srgb: bool,
    fbo: glow::Framebuffer,
    beam: xr::Swapchain<xr::OpenGlEs>,
    start: Instant,
    /// Monitor whose mode / removal the panel acts on.
    selected: MonitorId,
    /// PIN digits typed so far.
    pin_entry: String,
    /// Trigger state of each hand last frame (clicks are edges).
    was_pressed: [bool; 2],
    /// Hand that last pointed at the panel (gets the clicks).
    hand: usize,
    /// Pointer on the panel last frame (points).
    hover: Option<Pos2>,
    /// The panel mouse's button last frame.
    was_mouse: bool,
    /// Recent pointer positions of the panel's hand (for `PRESS_LOOKBACK`).
    trail: std::collections::VecDeque<(Instant, Pos2)>,
    /// Where the current press landed; the pointer stays there until the
    /// ray leaves `PRESS_SLOP` (then it's a drag, e.g. a slider).
    press: Option<Pos2>,
    /// A physical mouse drives the panel (Super+Esc): its cursor, button,
    /// and wheel not yet handed to egui. Wins over the rays.
    mouse: Option<PanelMouse>,
    /// What was drawn last; redraw when it changes.
    drawn: Option<String>,
    /// Something is drawn into the swapchain (it can be shown).
    ready: bool,
    /// Whole panel, or just the tab to open it.
    open: bool,
    /// `open` as last drawn (the image matches it).
    drawn_open: bool,
}

/// The part of the swapchain image shown: the whole panel or the tab.
#[derive(Debug, Clone, Copy)]
struct Region {
    /// Pixels, egui orientation (origin top left).
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Region {
    fn size_m(self) -> (f32, f32) {
        (
            self.w as f32 / WIDTH_PX as f32 * WIDTH_M,
            self.h as f32 / HEIGHT_PX as f32 * HEIGHT_M,
        )
    }

    /// Centre in panel-local metres (x right, y up).
    fn centre_m(self) -> (f32, f32) {
        let cx = (self.x as f32 + self.w as f32 / 2.0) / WIDTH_PX as f32 - 0.5;
        let cy = 0.5 - (self.y as f32 + self.h as f32 / 2.0) / HEIGHT_PX as f32;
        (cx * WIDTH_M, cy * HEIGHT_M)
    }

    /// Placement of a quad showing just this region.
    fn pose(self, at: Placement) -> xr::Posef {
        let (cx, cy) = self.centre_m();
        let offset = rot(
            at.pose.orientation,
            xr::Vector3f {
                x: cx,
                y: cy,
                z: 0.0,
            },
        );
        xr::Posef {
            orientation: at.pose.orientation,
            position: add(at.pose.position, offset),
        }
    }

    fn rect_points(self) -> egui::Rect {
        egui::Rect::from_min_size(
            Pos2::new(self.x as f32, self.y as f32) / PIXELS_PER_POINT,
            Vec2::new(self.w as f32, self.h as f32) / PIXELS_PER_POINT,
        )
    }
}

fn region(open: bool) -> Region {
    if open {
        Region {
            x: 0,
            y: 0,
            w: WIDTH_PX,
            h: HEIGHT_PX,
        }
    } else {
        Region {
            x: 0,
            y: 0,
            w: WIDTH_PX,
            h: STRIP_H_PX,
        }
    }
}

/// Where the panel is this frame, for drawing and hit-testing.
#[derive(Debug, Clone, Copy)]
pub struct Placement {
    pub pose: xr::Posef,
}

/// A hit of a ray on the panel.
struct Hit {
    /// Distance along the ray, metres.
    t: f32,
    /// Panel coordinates in points (egui: origin top left).
    pos: Pos2,
}

impl Panel {
    /// The GL functions (shared with the scenery).
    pub fn gl(&self) -> Arc<glow::Context> {
        self.gl.clone()
    }

    /// Needs the EGL context of the session current on this thread.
    pub fn new(
        open: bool,
        session: &xr::Session<xr::OpenGlEs>,
        get_proc_address: impl Fn(&str) -> *const std::ffi::c_void,
    ) -> Res<Self> {
        let gl = Arc::new(unsafe { glow::Context::from_loader_function(get_proc_address) });
        let painter =
            egui_glow::Painter::new(gl.clone(), "", None, false).map_err(err("egui painter"))?;
        let formats = session
            .enumerate_swapchain_formats()
            .map_err(err("swapchain formats"))?;
        // sRGB storage so the compositor reads egui's (gamma-space) colours
        // right; writes go in unconverted (sRGB write control off below).
        let srgb = formats.contains(&(GL_SRGB8_ALPHA8 as u32));
        let format = if srgb { GL_SRGB8_ALPHA8 } else { GL_RGBA8 } as u32;
        let create = |w: u32, h: u32, flags: xr::SwapchainCreateFlags| {
            session
                .create_swapchain(&xr::SwapchainCreateInfo {
                    create_flags: flags,
                    usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                        | xr::SwapchainUsageFlags::SAMPLED,
                    format,
                    sample_count: 1,
                    width: w,
                    height: h,
                    face_count: 1,
                    array_size: 1,
                    mip_count: 1,
                })
                .map_err(err("create panel swapchain"))
        };
        let swapchain = create(WIDTH_PX, HEIGHT_PX, xr::SwapchainCreateFlags::EMPTY)?;
        let images = swapchain
            .enumerate_images()
            .map_err(err("panel swapchain images"))?;
        let fbo = unsafe { gl.create_framebuffer() }.map_err(err("framebuffer"))?;

        // The beam: a static 4×4 image of one colour, stretched.
        let mut beam = create(4, 4, xr::SwapchainCreateFlags::STATIC_IMAGE)?;
        let beam_images = beam.enumerate_images().map_err(err("beam images"))?;
        let i = beam.acquire_image().map_err(err("beam acquire"))? as usize;
        beam.wait_image(xr::Duration::INFINITE)
            .map_err(err("beam wait"))?;
        unsafe {
            bind_target(&gl, fbo, beam_images[i], srgb);
            gl.viewport(0, 0, 4, 4);
            // premultiplied: light blue at 70 %
            gl.clear_color(0.42, 0.56, 0.7, 0.7);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.flush();
        }
        beam.release_image().map_err(err("beam release"))?;

        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::dark());
        ctx.global_style_mut(|s| {
            use egui::{FontId, TextStyle};
            s.text_styles = [
                (TextStyle::Small, FontId::proportional(12.0)),
                (TextStyle::Body, FontId::proportional(16.0)),
                (TextStyle::Button, FontId::proportional(16.0)),
                (TextStyle::Heading, FontId::proportional(20.0)),
                (TextStyle::Monospace, FontId::monospace(14.0)),
            ]
            .into();
            s.spacing.button_padding = Vec2::new(10.0, 6.0);
            s.spacing.item_spacing = Vec2::new(8.0, 8.0);
            s.interaction.tooltip_delay = f32::INFINITY;
        });
        Ok(Self {
            gl,
            painter,
            ctx,
            swapchain,
            images,
            srgb,
            fbo,
            beam,
            start: Instant::now(),
            selected: MonitorId(0),
            pin_entry: String::new(),
            was_pressed: [false; 2],
            hand: 1,
            hover: None,
            was_mouse: false,
            trail: std::collections::VecDeque::new(),
            press: None,
            mouse: None,
            drawn: None,
            ready: false,
            open,
            drawn_open: open,
        })
    }

    /// Centred under the monitors (`anchor` is where they are centred,
    /// `monitor_height` the tallest of them, metres), tilted to face the head.
    pub fn place(anchor: Anchor, distance: f32, monitor_height: f32) -> Placement {
        let d = distance * CLOSER;
        let drop = monitor_height / 2.0 + GAP_BELOW_M + HEIGHT_M / 2.0;
        let tilt = (drop / d).atan(); // face the eyes
        let yaw = anchor.yaw;
        let q_yaw = xr::Quaternionf {
            x: 0.0,
            y: (yaw / 2.0).sin(),
            z: 0.0,
            w: (yaw / 2.0).cos(),
        };
        // about +X by −tilt: the normal (+Z) turns up, towards the eyes
        let q_pitch = xr::Quaternionf {
            x: -(tilt / 2.0).sin(),
            y: 0.0,
            z: 0.0,
            w: (tilt / 2.0).cos(),
        };
        Placement {
            pose: xr::Posef {
                orientation: mul(q_yaw, q_pitch),
                position: xr::Vector3f {
                    x: anchor.position.x - yaw.sin() * d,
                    y: anchor.position.y - drop,
                    z: anchor.position.z - yaw.cos() * d,
                },
            },
        }
    }

    /// How far along `ray` it hits the panel (as shown), if it does.
    pub fn hit_distance(&self, at: Placement, ray: Ray) -> Option<f32> {
        hit(at, region(self.drawn_open), ray).map(|h| h.t)
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    /// The physical mouse takes over the panel (cursor in the middle) or
    /// gives it back.
    pub fn set_mouse(&mut self, on: bool) {
        self.mouse = on.then(|| PanelMouse {
            pos: region(self.drawn_open).rect_points().center(),
            pressed: false,
            scroll: 0.0,
        });
    }

    pub fn mouse_move(&mut self, dx: f32, dy: f32) {
        let rect = region(self.drawn_open).rect_points();
        if let Some(m) = &mut self.mouse {
            m.pos = rect.clamp(m.pos + Vec2::new(dx, dy) * MOUSE_SPEED);
        }
    }

    pub fn mouse_button(&mut self, pressed: bool) {
        if let Some(m) = &mut self.mouse {
            m.pressed = pressed;
        }
    }

    pub fn mouse_scroll(&mut self, px: f32) {
        if let Some(m) = &mut self.mouse {
            m.scroll += px;
        }
    }

    /// Handles the pointers and redraws if needed. Returns the actions
    /// clicked and the beam to show (if a ray hits the panel).
    pub fn update(
        &mut self,
        at: Placement,
        pointers: &[Pointer; 2],
        model: &Model,
    ) -> Res<(Vec<Action>, Option<(xr::Posef, xr::Extent2Df)>)> {
        // The hand that points at the panel; the other one if both do and
        // it pulls the trigger.
        let hits: Vec<Option<Hit>> = pointers
            .iter()
            .map(|p| p.ray.and_then(|r| hit(at, region(self.drawn_open), r)))
            .collect();
        if hits[self.hand].is_none()
            || (pointers[1 - self.hand].trigger && hits[1 - self.hand].is_some())
        {
            if let Some(h) = (0..2).find(|&h| hits[h].is_some() && h != self.hand) {
                self.hand = h;
            }
        }
        let hand = self.hand;
        let now = Instant::now();
        let mut hover = hits[hand].as_ref().map(|h| h.pos);
        let mut pressed = pointers[hand].trigger;
        let mut was = self.was_pressed[hand];
        let mut wheel = 0.0;
        if let Some(m) = &mut self.mouse {
            // The mouse's own cursor: no rays, no trigger jerk to undo.
            hover = Some(m.pos);
            was = self.was_mouse;
            pressed = m.pressed;
            self.was_mouse = m.pressed;
            wheel = std::mem::take(&mut m.scroll);
            self.trail.clear();
            self.press = None;
        }
        match hover {
            Some(pos) => self.trail.push_back((now, pos)),
            None => self.trail.clear(),
        }
        while self
            .trail
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > PRESS_LOOKBACK * 2)
        {
            self.trail.pop_front();
        }
        // Pulling the trigger jerks the controller: the press goes where the
        // ray was just before, and holds there through small wobbles.
        if pressed && !was {
            self.press = hover.map(|pos| {
                self.trail
                    .iter()
                    .rev()
                    .find(|(t, _)| now.duration_since(*t) >= PRESS_LOOKBACK)
                    .or(self.trail.front())
                    .map_or(pos, |&(_, p)| p)
            });
        }
        if let (Some(anchor), Some(pos)) = (self.press, hover)
            && pos.distance(anchor) > PRESS_SLOP
        {
            self.press = None; // a real drag
        }
        let target = self.press.filter(|_| pressed || was).or(hover);
        let mut events = Vec::new();
        match (hover, target) {
            (Some(_), Some(pos)) => {
                events.push(egui::Event::PointerMoved(pos));
                if pressed != was {
                    events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    });
                }
            }
            _ if self.hover.is_some() => {
                if was {
                    // released outside: no click
                    events.push(egui::Event::PointerButton {
                        pos: self.hover.unwrap_or_default(),
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: Default::default(),
                    });
                }
                events.push(egui::Event::PointerGone);
            }
            _ => {}
        }
        if !pressed {
            self.press = None;
        }
        if wheel != 0.0 {
            events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, wheel),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Default::default(),
            });
        }
        if self.mouse.is_none() {
            self.was_pressed = [pointers[0].trigger, pointers[1].trigger];
        }
        self.hover = hover;

        let beam = pointers[hand]
            .ray
            .filter(|_| self.mouse.is_none())
            .zip(hits[hand].as_ref())
            .and_then(|(r, h)| beam(r, h.t));

        // Redraw only on input, a change of what's shown, or egui asking.
        let shown = fingerprint(model, self.selected) + &self.open.to_string();
        let wanted = !events.is_empty()
            || self.drawn.as_deref() != Some(shown.as_str())
            || self.ctx.has_requested_repaint();
        let mut actions = Vec::new();
        if wanted {
            actions = self.draw(events, model)?;
            self.drawn = Some(fingerprint(model, self.selected) + &self.open.to_string());
        }
        Ok((actions, beam))
    }

    fn draw(&mut self, events: Vec<egui::Event>, model: &Model) -> Res<Vec<Action>> {
        let size = Vec2::new(
            WIDTH_PX as f32 / PIXELS_PER_POINT,
            HEIGHT_PX as f32 / PIXELS_PER_POINT,
        );
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(self.start.elapsed().as_secs_f64()),
            focused: true,
            events,
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(PIXELS_PER_POINT);
        let mut actions = Vec::new();
        let hover = self.hover;
        let selected = &mut self.selected;
        let pin_entry = &mut self.pin_entry;
        let open = self.open;
        let out = self.ctx.run_ui(raw, |ui| {
            if open {
                contents(ui, model, selected, pin_entry, &mut actions);
            } else {
                strip(ui, region(false).rect_points(), model, &mut actions);
            }
            if let Some(p) = hover {
                ui.ctx()
                    .layer_painter(egui::LayerId::new(
                        egui::Order::Foreground,
                        egui::Id::NULL.with("pointer"),
                    ))
                    .circle_filled(p, 5.0, Color32::from_rgb(120, 180, 255));
            }
        });
        let prims = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        let mut delta = out.textures_delta;

        let i = self
            .swapchain
            .acquire_image()
            .map_err(err("panel acquire"))? as usize;
        self.swapchain
            .wait_image(xr::Duration::INFINITE)
            .map_err(err("panel wait"))?;
        unsafe {
            bind_target(&self.gl, self.fbo, self.images[i], self.srgb);
            self.gl.viewport(0, 0, WIDTH_PX as i32, HEIGHT_PX as i32);
            self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
        }
        self.painter.paint_and_update_textures(
            [WIDTH_PX, HEIGHT_PX],
            out.pixels_per_point,
            &prims,
            &mut delta,
        );
        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.flush();
        }
        self.swapchain
            .release_image()
            .map_err(err("panel release"))?;
        self.ready = true;
        self.drawn_open = open;
        // A click on the status line / strip switches what's drawn next frame.
        for a in &actions {
            if let Action::SetOpen(o) = a {
                self.open = *o;
            }
        }
        Ok(actions)
    }

    /// The panel as a quad layer (once something is drawn).
    pub fn layer<'a>(
        &'a self,
        at: Placement,
        space: &'a xr::Space,
    ) -> Option<xr::CompositionLayerQuad<'a, xr::OpenGlEs>> {
        let r = region(self.drawn_open);
        let (w, h) = r.size_m();
        let y = if RECT_FROM_BOTTOM {
            HEIGHT_PX - r.y - r.h
        } else {
            r.y
        };
        self.ready.then(|| {
            xr::CompositionLayerQuad::new()
                .space(space)
                .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
                .eye_visibility(xr::EyeVisibility::BOTH)
                .sub_image(
                    xr::SwapchainSubImage::new()
                        .swapchain(&self.swapchain)
                        .image_array_index(0)
                        .image_rect(xr::Rect2Di {
                            offset: xr::Offset2Di {
                                x: r.x as i32,
                                y: y as i32,
                            },
                            extent: xr::Extent2Di {
                                width: r.w as i32,
                                height: r.h as i32,
                            },
                        }),
                )
                .pose(r.pose(at))
                .size(xr::Extent2Df {
                    width: w,
                    height: h,
                })
        })
    }

    pub fn beam_layer<'a>(
        &'a self,
        beam: (xr::Posef, xr::Extent2Df),
        space: &'a xr::Space,
    ) -> xr::CompositionLayerQuad<'a, xr::OpenGlEs> {
        xr::CompositionLayerQuad::new()
            .space(space)
            .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
            .eye_visibility(xr::EyeVisibility::BOTH)
            .sub_image(full(&self.beam, 4, 4))
            .pose(beam.0)
            .size(beam.1)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.painter.destroy();
        unsafe { self.gl.delete_framebuffer(self.fbo) };
    }
}

fn full(
    swapchain: &xr::Swapchain<xr::OpenGlEs>,
    w: u32,
    h: u32,
) -> xr::SwapchainSubImage<'_, xr::OpenGlEs> {
    xr::SwapchainSubImage::new()
        .swapchain(swapchain)
        .image_array_index(0)
        .image_rect(xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: w as i32,
                height: h as i32,
            },
        })
}

unsafe fn bind_target(gl: &glow::Context, fbo: glow::Framebuffer, image: u32, srgb: bool) {
    unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            NonZeroU32::new(image).map(glow::NativeTexture),
            0,
        );
        if srgb {
            // EXT_sRGB_write_control: store egui's colours as they are.
            gl.disable(GL_FRAMEBUFFER_SRGB_EXT);
        }
    }
}

/// Where `ray` meets the shown region of the panel, if it does (from the
/// front).
fn hit(at: Placement, r: Region, ray: Ray) -> Option<Hit> {
    let inv = conj(at.pose.orientation);
    let p = r.pose(at).position;
    let o = rot(inv, sub(ray.origin, p));
    let d = rot(inv, ray.dir);
    // local panel plane z = 0, front side +z
    if d.z >= -1e-4 || o.z <= 0.0 {
        return None;
    }
    let t = -o.z / d.z;
    let (x, y) = (o.x + d.x * t, o.y + d.y * t);
    let (w, h) = r.size_m();
    let (u, v) = (x / w + 0.5, 0.5 - y / h);
    if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
        return None;
    }
    Some(Hit {
        t,
        pos: Pos2::new(
            (r.x as f32 + u * r.w as f32) / PIXELS_PER_POINT,
            (r.y as f32 + v * r.h as f32) / PIXELS_PER_POINT,
        ),
    })
}

/// A thin quad from the controller to the hit point, turned about the ray
/// so that it faces up/back towards the user as much as it can.
pub(crate) fn beam(ray: Ray, t: f32) -> Option<(xr::Posef, xr::Extent2Df)> {
    let x = ray.dir; // quad's width runs along the ray
    // Prefer the quad's normal pointing back along the user's view; any
    // vector not parallel to the ray will do to build a frame.
    let up = xr::Vector3f {
        x: 0.0,
        y: 1.0,
        z: 0.0,
    };
    let z = normalize(cross(x, cross(up, x)))?;
    let z = if z.y < 0.0 { scale(z, -1.0) } else { z };
    let y = cross(z, x);
    let mid = add(ray.origin, scale(x, t / 2.0));
    Some((
        xr::Posef {
            orientation: from_axes(x, y, z),
            position: mid,
        },
        xr::Extent2Df {
            width: t,
            height: BEAM_WIDTH_M,
        },
    ))
}

/// Searching for servers and pairing: the list found, the PIN keypad.
fn pairing_ui(
    ui: &mut egui::Ui,
    view: &PairView,
    servers: &[Server],
    pin_entry: &mut String,
    actions: &mut Vec<Action>,
) {
    let warn = Color32::from_rgb(240, 150, 90);
    match view {
        PairView::Searching => {
            ui.label(RichText::new("Ищу серверы в сети…").heading());
        }
        PairView::Found(found) if found.is_empty() => {
            ui.label(RichText::new("Серверы не найдены").heading());
            ui.label(
                "Сервер запущен? На компе должен быть открыт UDP 47801 для домашней сети \
                 (ufw). Шлем и комп — в одной сети.",
            );
            if ui.button("Искать ещё раз").clicked() {
                actions.push(Action::Discover);
            }
        }
        PairView::Found(found) => {
            ui.label(RichText::new("Найдены серверы").heading());
            egui::Grid::new("found")
                .num_columns(4)
                .spacing(Vec2::new(16.0, 10.0))
                .show(ui, |ui| {
                    for f in found {
                        let code = headset_workspaces_transport::fingerprint_code(&f.fingerprint);
                        ui.label(RichText::new(&f.name).strong());
                        ui.label(RichText::new(f.addr.ip().to_string()).color(Color32::GRAY));
                        ui.label(RichText::new(format!("код {code}")).color(Color32::GRAY));
                        let known = servers.iter().any(|s| s.name == f.name);
                        let label = if known {
                            "Сопрячь заново"
                        } else {
                            "Сопрячь"
                        };
                        if !f.compatible {
                            ui.label(RichText::new("другая версия").color(warn));
                        } else if ui.button(label).clicked() {
                            actions.push(Action::PairWith(f.clone()));
                        }
                        ui.end_row();
                    }
                });
            if ui.button("Искать ещё раз").clicked() {
                actions.push(Action::Discover);
            }
        }
        PairView::Connecting(name) => {
            ui.label(RichText::new(format!("Подключаюсь к {name}…")).heading());
        }
        PairView::EnterPin {
            name,
            attempts,
            code,
        } => {
            ui.label(RichText::new(format!("PIN с экрана компа ({name})")).heading());
            ui.label(
                RichText::new(format!(
                    "Код сервера: {code} — должен совпасть с кодом в уведомлении. Попыток: {attempts}"
                ))
                .color(warn),
            );
            ui.horizontal(|ui| {
                let shown: String = (0..6)
                    .map(|i| pin_entry.chars().nth(i).unwrap_or('_'))
                    .enumerate()
                    .flat_map(|(i, c)| if i == 3 { vec![' ', c] } else { vec![c] })
                    .collect();
                ui.label(RichText::new(shown).monospace().size(28.0));
            });
            let key = |ui: &mut egui::Ui, label: &str| {
                ui.add_sized(Vec2::new(70.0, 40.0), egui::Button::new(label))
                    .clicked()
            };
            egui::Grid::new("keypad")
                .spacing(Vec2::new(8.0, 6.0))
                .show(ui, |ui| {
                    for row in [["1", "2", "3"], ["4", "5", "6"], ["7", "8", "9"]] {
                        for d in row {
                            if key(ui, d) && pin_entry.len() < 6 {
                                pin_entry.push_str(d);
                            }
                        }
                        ui.end_row();
                    }
                    if key(ui, "Стереть") {
                        pin_entry.pop();
                    }
                    if key(ui, "0") && pin_entry.len() < 6 {
                        pin_entry.push('0');
                    }
                    if ui
                        .add_enabled(
                            pin_entry.len() == 6,
                            egui::Button::new("OK").min_size(Vec2::new(70.0, 40.0)),
                        )
                        .clicked()
                    {
                        actions.push(Action::SubmitPin(std::mem::take(pin_entry)));
                    }
                    ui.end_row();
                });
        }
        PairView::Failed(e) => {
            ui.label(RichText::new("Не получилось").heading().color(warn));
            let e: String = e.chars().take(140).collect();
            ui.label(e);
            if ui.button("Искать ещё раз").clicked() {
                actions.push(Action::Discover);
            }
        }
    }
    ui.add_space(8.0);
    if ui.button("Закрыть").clicked() {
        actions.push(Action::ClosePairing);
    }
}

/// Panel background.
const FILL: Color32 = Color32::from_rgba_premultiplied(16, 17, 21, 225);

/// The folded panel: just the status line; a click unfolds it.
fn strip(ui: &mut egui::Ui, rect: egui::Rect, m: &Model, actions: &mut Vec<Action>) {
    let inner = rect.shrink(2.0);
    ui.painter().rect_filled(inner, 14.0, FILL);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner.shrink2(Vec2::new(16.0, 0.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    status_line(&mut child, m);
    let id = egui::Id::NULL.with("strip");
    if ui.interact(inner, id, egui::Sense::click()).clicked() {
        actions.push(Action::SetOpen(true));
    }
}

/// Connection dot, server · route, stats.
fn status_line(ui: &mut egui::Ui, m: &Model) {
    let (t, st) = (m.target, m.status);
    let server = m.servers.get(t.server);
    if t.connect && !st.connected && st.cert_changed.is_some() {
        let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
        ui.painter()
            .circle_filled(r.center(), 6.0, Color32::from_rgb(230, 90, 70));
        ui.label(
            RichText::new(format!(
                "{}: сертификат сервера изменился — открой панель",
                server.map_or("?", |s| s.name.as_str())
            ))
            .strong()
            .color(Color32::from_rgb(240, 150, 90)),
        );
        return;
    }
    let (dot, text) = match (t.connect, st.connected) {
        (false, _) => (Color32::GRAY, "Отключено".to_owned()),
        (true, true) => (
            Color32::from_rgb(90, 200, 110),
            format!(
                "{} · {}",
                server.map_or("?", |s| s.name.as_str()),
                route_label(server, st.address)
            ),
        ),
        (true, false) => (
            Color32::from_rgb(230, 180, 60),
            format!(
                "Подключение: {} · {}…",
                server.map_or("?", |s| s.name.as_str()),
                route_label(server, st.address)
            ),
        ),
    };
    let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
    ui.painter().circle_filled(r.center(), 6.0, dot);
    ui.label(RichText::new(text).strong());
    if t.connect && st.connected {
        let s = st.stats;
        let mut line = format!("{:.0} fps · {:.1} Мбит/с", s.fps, s.mbps);
        if s.rtt_ms.is_finite() {
            line += &format!(" · {:.0} мс", s.rtt_ms);
        }
        if s.limit_kbps > 0 {
            line += &format!(" · лимит {:.1}", s.limit_kbps as f32 / 1000.0);
        }
        if st.economy {
            line += " · эконом";
        }
        if m.mic.1 {
            line += " · микрофон";
        }
        ui.label(RichText::new(line).color(Color32::LIGHT_GRAY));
    }
}

/// The panel's widgets.
fn contents(
    ui: &mut egui::Ui,
    m: &Model,
    selected: &mut MonitorId,
    pin_entry: &mut String,
    actions: &mut Vec<Action>,
) {
    let frame = egui::Frame::default()
        .fill(FILL)
        .corner_radius(18.0)
        .inner_margin(16.0);
    frame.show(ui, |ui| {
        ui.set_min_size(ui.available_size());
        let t = m.target;
        let st = m.status;
        let server = m.servers.get(t.server);

        // Status line; a click on it folds the panel.
        ui.horizontal(|ui| {
            let status = ui.scope(|ui| status_line(ui, m)).response.rect;
            let id = egui::Id::NULL.with("status");
            if ui.interact(status, id, egui::Sense::click()).clicked() {
                actions.push(Action::SetOpen(false));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if t.connect {
                    "Отключить"
                } else {
                    "Подключить"
                };
                if ui.button(label).clicked() {
                    actions.push(Action::SetTarget(Target {
                        connect: !t.connect,
                        ..t.clone()
                    }));
                }
            });
        });
        if t.connect
            && !st.connected
            && let Some(fp) = &st.cert_changed
        {
            // Not a network hiccup: someone else may be answering.
            ui.label(
                RichText::new(
                    "Сертификат сервера изменился. Если ты пересоздал сервер или его ключ — доверься; иначе это может быть чужой сервер.",
                )
                .color(Color32::from_rgb(240, 150, 90)),
            );
            ui.horizontal(|ui| {
                let short: String = fp.chars().take(23).collect();
                ui.label(RichText::new(format!("новый: {short}…")).small().color(Color32::GRAY));
                if ui.button("Доверять новому").clicked() {
                    actions.push(Action::TrustNewCertificate);
                }
            });
        } else if t.connect
            && !st.connected
            && let Some(e) = &st.error
        {
            let e: String = e.chars().take(110).collect();
            ui.label(
                RichText::new(e)
                    .small()
                    .color(Color32::from_rgb(230, 120, 100)),
            );
        }
        ui.separator();

        if let Some(view) = &m.pairing {
            pairing_ui(ui, view, m.servers, pin_entry, actions);
            return;
        }
        pin_entry.clear();

        egui::Grid::new("controls")
            .num_columns(2)
            .spacing(Vec2::new(14.0, 8.0))
            .show(ui, |ui| {
                ui.label("Сервер");
                ui.horizontal(|ui| {
                    for (i, s) in m.servers.iter().enumerate() {
                        if ui.selectable_label(t.server == i, &s.name).clicked() && t.server != i {
                            actions.push(Action::SetTarget(Target {
                                server: i,
                                route: None,
                                connect: true,
                                ..t.clone()
                            }));
                        }
                    }
                    if ui.button("Найти…").clicked() {
                        actions.push(Action::Discover);
                    }
                });
                ui.end_row();

                ui.label("Маршрут");
                ui.horizontal(|ui| {
                    if ui.selectable_label(t.route.is_none(), "Авто").clicked() && t.route.is_some()
                    {
                        actions.push(Action::SetTarget(Target {
                            route: None,
                            connect: true,
                            ..t.clone()
                        }));
                    }
                    if let Some(s) = server {
                        for i in 0..s.addresses.len() {
                            let label = route_label(Some(s), Some(i));
                            if ui.selectable_label(t.route == Some(i), label).clicked()
                                && t.route != Some(i)
                            {
                                actions.push(Action::SetTarget(Target {
                                    route: Some(i),
                                    connect: true,
                                    ..t.clone()
                                }));
                            }
                        }
                    }
                });
                ui.end_row();

                ui.label("Экономия");
                ui.horizontal(|ui| {
                    for (mode, label) in [
                        (EconomyMode::Auto, "Авто"),
                        (EconomyMode::On, "Вкл"),
                        (EconomyMode::Off, "Выкл"),
                    ] {
                        if ui.selectable_label(t.economy == mode, label).clicked()
                            && t.economy != mode
                        {
                            actions.push(Action::SetTarget(Target {
                                economy: mode,
                                ..t.clone()
                            }));
                        }
                    }
                });
                ui.end_row();

                ui.label("Монитор");
                ui.horizontal(|ui| {
                    if !m.monitors.iter().any(|i| i.id == *selected) {
                        *selected = MonitorId(0);
                    }
                    for info in &m.monitors {
                        if ui
                            .selectable_label(*selected == info.id, format!("VR-{}", info.id.0 + 1))
                            .clicked()
                        {
                            *selected = info.id;
                        }
                    }
                    let connected = t.connect && st.connected;
                    // Left to right as on the arc (and in Hyprland).
                    let mut by_x: Vec<&MonitorInfo> = m.monitors.clone();
                    by_x.sort_by_key(|i| i.x);
                    let at = by_x.iter().position(|i| i.id == *selected);
                    let can_left = connected && at.is_some_and(|i| i > 0);
                    let can_right = connected && at.is_some_and(|i| i + 1 < by_x.len());
                    if ui.add_enabled(can_left, egui::Button::new("Влево")).clicked() {
                        actions.push(Action::MoveMonitor(*selected, true));
                    }
                    if ui.add_enabled(can_right, egui::Button::new("Вправо")).clicked() {
                        actions.push(Action::MoveMonitor(*selected, false));
                    }
                    ui.add_space(12.0);
                    if ui
                        .add_enabled(
                            connected && m.monitors.len() < 3,
                            egui::Button::new("+ Добавить"),
                        )
                        .clicked()
                    {
                        actions.push(Action::AddMonitor);
                    }
                    if ui
                        .add_enabled(
                            connected && *selected != MonitorId(0),
                            egui::Button::new("− Убрать"),
                        )
                        .clicked()
                    {
                        actions.push(Action::RemoveMonitor(*selected));
                    }
                });
                ui.end_row();

                ui.label("Режим");
                ui.horizontal(|ui| {
                    let current = m.monitors.iter().find(|i| i.id == *selected);
                    for (label, w, h, s) in MODES {
                        let on = current.is_some_and(|c| {
                            (c.width, c.height) == (w, h) && c.scale_milli.abs_diff(s) <= 5
                        });
                        let enabled = current.is_some() && t.connect && st.connected;
                        if ui
                            .add_enabled(enabled, egui::Button::selectable(on, label))
                            .clicked()
                            && !on
                        {
                            actions.push(Action::SetMode {
                                id: *selected,
                                width: w,
                                height: h,
                                scale_milli: s,
                            });
                        }
                    }
                });
                ui.end_row();

                ui.label("Размер");
                ui.horizontal(|ui| {
                    let w = m.width;
                    if ui
                        .add_enabled(w > WIDTH_MIN + 1e-3, egui::Button::new(" − "))
                        .clicked()
                    {
                        actions.push(Action::SetWidth((w - WIDTH_STEP).max(WIDTH_MIN)));
                    }
                    // 16:9 diagonal in inches, and how far away it is
                    let diagonal = w * (16.0f32.hypot(9.0) / 16.0) / 0.0254;
                    ui.label(format!("{diagonal:.0}\""));
                    if ui
                        .add_enabled(w < WIDTH_MAX - 1e-3, egui::Button::new(" + "))
                        .clicked()
                    {
                        actions.push(Action::SetWidth((w + WIDTH_STEP).min(WIDTH_MAX)));
                    }
                });
                ui.end_row();

                ui.label("Расстояние");
                ui.horizontal(|ui| {
                    let d = m.distance;
                    if ui
                        .add_enabled(d > DISTANCE_MIN + 1e-3, egui::Button::new(" − "))
                        .clicked()
                    {
                        actions.push(Action::SetDistance((d - DISTANCE_STEP).max(DISTANCE_MIN)));
                    }
                    ui.label(format!("{d:.1} м"));
                    if ui
                        .add_enabled(d < DISTANCE_MAX - 1e-3, egui::Button::new(" + "))
                        .clicked()
                    {
                        actions.push(Action::SetDistance((d + DISTANCE_STEP).min(DISTANCE_MAX)));
                    }
                });
                ui.end_row();

                ui.label("Изгиб");
                ui.horizontal(|ui| {
                    for (label, r) in CURVES {
                        let on = (m.curve - r).abs() < 0.05;
                        if ui.selectable_label(on, label).clicked() && !on {
                            actions.push(Action::SetCurve(r));
                        }
                    }
                });
                ui.end_row();

                ui.label("Звук");
                ui.horizontal(|ui| {
                    if ui.selectable_label(m.sound.0, "Звук с компа").clicked() {
                        actions.push(Action::SetSound(!m.sound.0));
                    }
                    let (wanted, live) = m.mic;
                    if ui.selectable_label(wanted, "Микрофон").clicked() {
                        actions.push(Action::SetMic(!wanted));
                    }
                    if wanted && !live {
                        ui.label(
                            RichText::new("нужно разрешение / нет связи").color(Color32::GRAY),
                        );
                    }
                });
                ui.end_row();

                ui.label("Вид");
                ui.horizontal(|ui| {
                    if let Some(on) = m.passthrough
                        && ui.selectable_label(on, "Смешанная реальность").clicked()
                    {
                        actions.push(Action::SetPassthrough(!on));
                    }
                    if ui.button("Центрировать").clicked() {
                        actions.push(Action::Recenter);
                    }
                    if ui.button("Клавиатура").clicked() {
                        actions.push(Action::ShowKeyboard);
                    }
                });
                ui.end_row();
                // The desk window: its own row (the "Вид" row is full).
                if let Some(d) = m.desk
                    && m.passthrough == Some(false)
                {
                    ui.label("Стол");
                    ui.horizontal(|ui| match d.countdown {
                        Some(n) => {
                            ui.label(
                                RichText::new(format!("Положи контроллеры вдоль края стола… {n}"))
                                    .color(Color32::LIGHT_BLUE),
                            );
                        }
                        None => {
                            let label = if d.marked { "Отметить заново" } else { "Окно на стол" };
                            if ui.button(label).clicked() {
                                actions.push(Action::MarkDesk);
                            }
                            if d.marked && ui.button("Убрать").clicked() {
                                actions.push(Action::ClearDesk);
                            }
                            if d.failed {
                                ui.label(RichText::new("не видно контроллеры").color(Color32::GRAY));
                            }
                        }
                    });
                    ui.end_row();
                }
            });
    });
}

/// "LAN 192.168.1.134" etc. for a server's address `i`.
fn route_label(server: Option<&Server>, i: Option<usize>) -> String {
    let Some(addr) = server.zip(i).and_then(|(s, i)| s.addresses.get(i)) else {
        return "авто".into();
    };
    let host = addr.rsplit_once(':').map_or(addr.as_str(), |(h, p)| {
        if p.parse::<u16>().is_ok() && !h.contains(':') {
            h
        } else {
            addr.as_str()
        }
    });
    let kind = host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok()
        .map(route_kind);
    match kind {
        Some(RouteKind::Lan) => format!("LAN {host}"),
        Some(RouteKind::Tailscale) => format!("Tailscale {host}"),
        _ => host.to_owned(),
    }
}

/// Everything shown, to tell when a redraw is due (stats rounded as shown).
fn fingerprint(m: &Model, selected: MonitorId) -> String {
    let s = m.status;
    format!(
        "{:?}|{}{:?}{}{:?}|{:.0}/{:.1}/{:.0}/{}|{:?}|{:?}|{selected:?}",
        m.target,
        s.connected,
        s.address,
        s.economy,
        (&s.error, &s.cert_changed),
        s.stats.fps,
        s.stats.mbps,
        s.stats.rtt_ms,
        s.stats.limit_kbps,
        m.monitors
            .iter()
            .map(|i| (i.id, i.width, i.height, i.scale_milli, i.x))
            .collect::<Vec<_>>(),
        m.passthrough,
    ) + &format!("{:?}{:?}", m.pairing, m.desk)
        + &format!(
            "{:.2}/{:.2}/{:.2}/{:?}",
            m.width, m.curve, m.distance, m.mic
        )
}

// --- small vector maths -----------------------------------------------------

pub(crate) fn add(a: xr::Vector3f, b: xr::Vector3f) -> xr::Vector3f {
    xr::Vector3f {
        x: a.x + b.x,
        y: a.y + b.y,
        z: a.z + b.z,
    }
}

pub(crate) fn sub(a: xr::Vector3f, b: xr::Vector3f) -> xr::Vector3f {
    xr::Vector3f {
        x: a.x - b.x,
        y: a.y - b.y,
        z: a.z - b.z,
    }
}

pub(crate) fn scale(a: xr::Vector3f, k: f32) -> xr::Vector3f {
    xr::Vector3f {
        x: a.x * k,
        y: a.y * k,
        z: a.z * k,
    }
}

pub(crate) fn cross(a: xr::Vector3f, b: xr::Vector3f) -> xr::Vector3f {
    xr::Vector3f {
        x: a.y * b.z - a.z * b.y,
        y: a.z * b.x - a.x * b.z,
        z: a.x * b.y - a.y * b.x,
    }
}

pub(crate) fn normalize(a: xr::Vector3f) -> Option<xr::Vector3f> {
    let len = (a.x * a.x + a.y * a.y + a.z * a.z).sqrt();
    (len > 1e-5).then(|| scale(a, 1.0 / len))
}

pub(crate) fn conj(q: xr::Quaternionf) -> xr::Quaternionf {
    xr::Quaternionf {
        x: -q.x,
        y: -q.y,
        z: -q.z,
        w: q.w,
    }
}

fn mul(a: xr::Quaternionf, b: xr::Quaternionf) -> xr::Quaternionf {
    xr::Quaternionf {
        w: a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
        x: a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
        y: a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
        z: a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w,
    }
}

pub(crate) fn rot(q: xr::Quaternionf, v: xr::Vector3f) -> xr::Vector3f {
    let r = crate::controls::rotate(q, [v.x, v.y, v.z]);
    xr::Vector3f {
        x: r[0],
        y: r[1],
        z: r[2],
    }
}

/// Quaternion of the rotation whose matrix columns are `x`, `y`, `z`.
fn from_axes(x: xr::Vector3f, y: xr::Vector3f, z: xr::Vector3f) -> xr::Quaternionf {
    let (m00, m11, m22) = (x.x, y.y, z.z);
    let trace = m00 + m11 + m22;
    if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        xr::Quaternionf {
            w: 0.25 * s,
            x: (y.z - z.y) / s,
            y: (z.x - x.z) / s,
            z: (x.y - y.x) / s,
        }
    } else if m00 > m11 && m00 > m22 {
        let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
        xr::Quaternionf {
            w: (y.z - z.y) / s,
            x: 0.25 * s,
            y: (y.x + x.y) / s,
            z: (z.x + x.z) / s,
        }
    } else if m11 > m22 {
        let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
        xr::Quaternionf {
            w: (z.x - x.z) / s,
            x: (y.x + x.y) / s,
            y: 0.25 * s,
            z: (z.y + y.z) / s,
        }
    } else {
        let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
        xr::Quaternionf {
            w: (x.y - y.x) / s,
            x: (z.x + x.z) / s,
            y: (z.y + y.z) / s,
            z: 0.25 * s,
        }
    }
}
