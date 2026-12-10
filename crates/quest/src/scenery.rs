//! The space around the monitors when mixed reality is off: instead of a
//! black void, a night sky (stars, aurora, a glowing horizon, mountains)
//! over a dark floor at the real floor height — enough to give the room depth.
//!
//! One projection layer under everything else. Each eye is a full-screen
//! triangle whose fragment shader casts a ray per pixel (no geometry); it
//! is drawn at reduced resolution, since it's all gradients.

use std::sync::Arc;

use glow::HasContext as _;
use openxr as xr;

type Res<T> = Result<T, String>;

fn err<E: std::fmt::Debug>(what: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{what}: {e:?}")
}

const GL_SRGB8_ALPHA8: i64 = 0x8C43;
const GL_RGBA8: i64 = 0x8058;
const GL_FRAMEBUFFER_SRGB_EXT: u32 = 0x8DB9;
/// Share of the recommended eye resolution (gradients don't need more).
const SCALE: f32 = 0.5;
/// Floor height below the LOCAL origin when the headset can't tell.
const DEFAULT_FLOOR_Y: f32 = -1.6;

const VERTEX: &str = r#"#version 300 es
out vec2 uv;
void main() {
    // One triangle covering the viewport.
    vec2 p = vec2(float((gl_VertexID & 1) << 2), float((gl_VertexID & 2) << 1)) - 1.0;
    uv = p * 0.5 + 0.5;
    gl_Position = vec4(p, 0.0, 1.0);
}
"#;

/// Colours are written as sRGB values (sRGB write conversion off).
/// A night sky: stars, aurora curtains over a horizon glow that goes from
/// blue to violet to amber around you, a mountain silhouette far away; a
/// dark floor that catches a little of the glow towards the horizon.
const FRAGMENT: &str = r#"#version 300 es
precision highp float;
in vec2 uv;
out vec4 color;
uniform vec4 tan_lrdu;   // fov tangents: left, right, down, up
uniform vec4 orient;     // eye orientation (quaternion x y z w)
uniform vec3 eye;        // eye position
uniform float floor_y;
uniform float time;      // seconds

const float PI = 3.14159265;
// The floor's own colours (fixed: nothing in the sky moves them).
const vec3 FLOOR_FAR = vec3(0.115, 0.050, 0.120);

vec3 rotate(vec4 q, vec3 v) {
    vec3 t = 2.0 * cross(q.xyz, v);
    return v + q.w * t + cross(q.xyz, t);
}

float hash(vec3 p) {
    p = fract(p * 0.3183099 + 0.1);
    p *= 17.0;
    return fract(p.x * p.y * p.z * (p.x + p.y + p.z));
}

// Smooth periodic noise around the horizon (az in radians).
float ridge(float az, float scale, float seed) {
    float h = 0.0;
    float a = 0.5;
    for (int i = 0; i < 5; i++) {
        float f = scale * pow(2.0, float(i));
        h += a * (0.5 + 0.5 * sin(az * f + seed * float(i + 1) * 1.7)
                       * cos(az * f * 0.5 + seed * 2.3 + float(i)));
        a *= 0.5;
    }
    return h;
}

// Horizon glow colour around you: blue, violet, magenta, amber.
vec3 glow_at(float az) {
    float t = 0.5 + 0.5 * sin(az - 0.6);
    vec3 blue   = vec3(0.16, 0.18, 0.50);
    vec3 violet = vec3(0.42, 0.16, 0.48);
    vec3 amber  = vec3(0.80, 0.36, 0.20);
    return t < 0.5 ? mix(blue, violet, t * 2.0) : mix(violet, amber, t * 2.0 - 1.0);
}

void main() {
    vec3 d = normalize(rotate(orient, vec3(
        mix(tan_lrdu.x, tan_lrdu.y, uv.x),
        mix(tan_lrdu.z, tan_lrdu.w, uv.y),
        -1.0)));
    float az = atan(d.x, -d.z);
    float el = asin(clamp(d.y, -1.0, 1.0));
    vec3 glow = glow_at(az);
    vec3 night = vec3(0.012, 0.010, 0.030);
    vec3 c;
    if (d.y >= 0.0) {
        // Sky: night above, the glow rising from the horizon.
        c = mix(glow * 0.55, night, smoothstep(0.0, 0.55, el));
        // Aurora: thin vertical curtains, swaying slowly.
        float sway = time * 0.03;
        float curtains = ridge(az + sway, 18.0, 3.1) * ridge(az - sway * 0.7, 41.0, 7.3);
        curtains = pow(clamp(curtains * 1.6, 0.0, 1.0), 3.0);
        float height = smoothstep(0.0, 0.05, el) * exp(-el * 3.2);
        c += glow * curtains * height * 0.9;
        // Stars, still, fading into the glow. Each sits well inside its
        // cell and is drawn at least ~1.5 pixels wide with a soft edge, so
        // it doesn't shimmer as the head moves.
        vec3 cell = floor(d * 200.0);
        float h = hash(cell);
        if (h > 0.985) {
            vec3 jitter = vec3(hash(cell + 1.3), hash(cell + 2.7), hash(cell + 4.1)) - 0.5;
            vec3 centre = normalize((cell + 0.5 + jitter * 0.4) / 200.0);
            float pixel = length(fwidth(d));
            float r = max(0.0016, pixel * 1.5);
            float spot = smoothstep(r, r * 0.3, length(d - centre));
            float bright = 0.45 + 0.55 * fract(h * 97.0);
            // Same light whatever the size it's drawn at.
            bright *= min(1.0, pow(0.0016 / r, 2.0) * 1.5);
            c += vec3(0.85, 0.88, 1.0) * spot * bright * smoothstep(0.05, 0.35, el);
        }
        // Mountains far away: a dark silhouette over the glow.
        float m = 0.012 + 0.055 * ridge(az, 2.0, 1.3) * (0.6 + 0.4 * ridge(az, 5.0, 4.7));
        float edge = smoothstep(m + 0.002, m - 0.002, el);
        // Rock: the floor's far colour at the foot, darker up the slope,
        // so the floor runs into the mountains without a seam.
        vec3 rock = mix(FLOOR_FAR, vec3(0.018, 0.016, 0.040), smoothstep(0.0, m, el));
        c = mix(c, rock, edge);
    } else {
        // Floor: three-colour gradient in the sky's tones — deep blue at
        // your feet, violet further out, dusky magenta at the edge.
        float s = (floor_y - eye.y) / d.y;
        vec3 p = eye + s * d;
        float dist = length(p.xz - eye.xz);
        float t = 1.0 - exp(-dist * 0.07);
        vec3 near = vec3(0.020, 0.028, 0.085);
        vec3 mid  = vec3(0.075, 0.035, 0.110);
        vec3 edge = FLOOR_FAR;
        c = t < 0.5 ? mix(near, mid, t * 2.0) : mix(mid, edge, t * 2.0 - 1.0);
    }
    color = vec4(c, 1.0);
}
"#;

pub struct Scenery {
    gl: Arc<glow::Context>,
    program: glow::Program,
    vao: glow::VertexArray,
    fbo: glow::Framebuffer,
    swapchain: xr::Swapchain<xr::OpenGlEs>,
    images: Vec<u32>,
    srgb: bool,
    /// One eye's size; the swapchain holds both side by side.
    eye: (i32, i32),
    /// The room's floor (STAGE origin) relative to the LOCAL space.
    stage: Option<xr::Space>,
    loc: Locations,
    start: std::time::Instant,
}

struct Locations {
    tan: Option<glow::UniformLocation>,
    orient: Option<glow::UniformLocation>,
    eye: Option<glow::UniformLocation>,
    floor_y: Option<glow::UniformLocation>,
    time: Option<glow::UniformLocation>,
}

impl Scenery {
    /// Needs the session's EGL context current on this thread.
    pub fn new(
        gl: Arc<glow::Context>,
        instance: &xr::Instance,
        system: xr::SystemId,
        session: &xr::Session<xr::OpenGlEs>,
    ) -> Res<Self> {
        let views = instance
            .enumerate_view_configuration_views(system, xr::ViewConfigurationType::PRIMARY_STEREO)
            .map_err(err("view configuration"))?;
        let v = views.first().ok_or("no views")?;
        let eye = (
            ((v.recommended_image_rect_width as f32 * SCALE) as i32).max(256),
            ((v.recommended_image_rect_height as f32 * SCALE) as i32).max(256),
        );
        let formats = session
            .enumerate_swapchain_formats()
            .map_err(err("swapchain formats"))?;
        let srgb = formats.contains(&(GL_SRGB8_ALPHA8 as u32));
        let swapchain = session
            .create_swapchain(&xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT,
                format: if srgb { GL_SRGB8_ALPHA8 } else { GL_RGBA8 } as u32,
                sample_count: 1,
                width: eye.0 as u32 * 2,
                height: eye.1 as u32,
                face_count: 1,
                array_size: 1,
                mip_count: 1,
            })
            .map_err(err("scenery swapchain"))?;
        let images = swapchain
            .enumerate_images()
            .map_err(err("scenery images"))?;
        let stage = session
            .create_reference_space(xr::ReferenceSpaceType::STAGE, xr::Posef::IDENTITY)
            .inspect_err(|e| log::info!("no STAGE space ({e:?}): floor at {DEFAULT_FLOOR_Y} m"))
            .ok();
        unsafe {
            let program = gl.create_program().map_err(err("program"))?;
            for (kind, src) in [
                (glow::VERTEX_SHADER, VERTEX),
                (glow::FRAGMENT_SHADER, FRAGMENT),
            ] {
                let s = gl.create_shader(kind).map_err(err("shader"))?;
                gl.shader_source(s, src);
                gl.compile_shader(s);
                if !gl.get_shader_compile_status(s) {
                    return Err(format!("scenery shader: {}", gl.get_shader_info_log(s)));
                }
                gl.attach_shader(program, s);
                gl.delete_shader(s);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(format!(
                    "scenery program: {}",
                    gl.get_program_info_log(program)
                ));
            }
            let loc = Locations {
                tan: gl.get_uniform_location(program, "tan_lrdu"),
                orient: gl.get_uniform_location(program, "orient"),
                eye: gl.get_uniform_location(program, "eye"),
                floor_y: gl.get_uniform_location(program, "floor_y"),
                time: gl.get_uniform_location(program, "time"),
            };
            let vao = gl.create_vertex_array().map_err(err("vao"))?;
            let fbo = gl.create_framebuffer().map_err(err("framebuffer"))?;
            log::info!("scenery: {}x{} per eye", eye.0, eye.1);
            Ok(Self {
                gl,
                program,
                vao,
                fbo,
                swapchain,
                images,
                srgb,
                eye,
                stage,
                loc,
                start: std::time::Instant::now(),
            })
        }
    }

    /// Draws both eyes for `time`; returns the views to put in the layer
    /// (none while the head isn't tracked yet).
    pub fn render(
        &mut self,
        session: &xr::Session<xr::OpenGlEs>,
        space: &xr::Space,
        time: xr::Time,
    ) -> Res<Option<[xr::View; 2]>> {
        let (state, views) = session
            .locate_views(xr::ViewConfigurationType::PRIMARY_STEREO, time, space)
            .map_err(err("locate views"))?;
        // Before tracking starts the poses are garbage (a zero quaternion
        // fails the frame): no scenery until they're valid.
        let valid = xr::ViewStateFlags::ORIENTATION_VALID | xr::ViewStateFlags::POSITION_VALID;
        if !state.contains(valid) {
            return Ok(None);
        }
        let views: [xr::View; 2] = [
            *views.first().ok_or("no left view")?,
            *views.get(1).ok_or("no right view")?,
        ];
        let floor_y = self
            .stage
            .as_ref()
            .and_then(|s| s.locate(space, time).ok())
            .filter(|l| {
                l.location_flags
                    .contains(xr::SpaceLocationFlags::POSITION_VALID)
            })
            .map_or(DEFAULT_FLOOR_Y, |l| l.pose.position.y);

        let i = self
            .swapchain
            .acquire_image()
            .map_err(err("scenery acquire"))? as usize;
        self.swapchain
            .wait_image(xr::Duration::INFINITE)
            .map_err(err("scenery wait"))?;
        let gl = &self.gl;
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                std::num::NonZeroU32::new(self.images[i]).map(glow::NativeTexture),
                0,
            );
            if self.srgb {
                gl.disable(GL_FRAMEBUFFER_SRGB_EXT);
            }
            gl.disable(glow::BLEND);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::SCISSOR_TEST);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.uniform_1_f32(self.loc.floor_y.as_ref(), floor_y);
            gl.uniform_1_f32(
                self.loc.time.as_ref(),
                self.start.elapsed().as_secs_f32() % 3600.0,
            );
            for (e, v) in views.iter().enumerate() {
                gl.viewport(e as i32 * self.eye.0, 0, self.eye.0, self.eye.1);
                gl.uniform_4_f32(
                    self.loc.tan.as_ref(),
                    v.fov.angle_left.tan(),
                    v.fov.angle_right.tan(),
                    v.fov.angle_down.tan(),
                    v.fov.angle_up.tan(),
                );
                let q = v.pose.orientation;
                gl.uniform_4_f32(self.loc.orient.as_ref(), q.x, q.y, q.z, q.w);
                let p = v.pose.position;
                gl.uniform_3_f32(self.loc.eye.as_ref(), p.x, p.y, p.z);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.flush();
        }
        self.swapchain
            .release_image()
            .map_err(err("scenery release"))?;
        Ok(Some(views))
    }

    /// One eye of the layer.
    pub fn sub_image(&self, eye: usize) -> xr::SwapchainSubImage<'_, xr::OpenGlEs> {
        xr::SwapchainSubImage::new()
            .swapchain(&self.swapchain)
            .image_rect(xr::Rect2Di {
                offset: xr::Offset2Di {
                    x: eye as i32 * self.eye.0,
                    y: 0,
                },
                extent: xr::Extent2Di {
                    width: self.eye.0,
                    height: self.eye.1,
                },
            })
    }
}
