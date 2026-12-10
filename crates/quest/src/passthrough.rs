//! The headset's cameras: mixed reality, and a window onto the real desk (keyboard, mouse, hands) in the scenery:
//! projected passthrough — the cameras are shown only on a flat rectangle
//! lying on the desk, everything else stays ours.
//!
//! The zone is marked with the two controllers lying along the desk's
//! front edge (its left and right ends); it's kept in the STAGE space (the floor the headset
//! knows), so a recenter doesn't move it.

use std::ptr;

use openxr as xr;
use xr::sys;
use xr::sys::Handle as _;

type Res<T> = Result<T, String>;

/// The rectangle on the desk, in STAGE space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zone {
    pub centre: xr::Vector3f,
    /// Rotation about the vertical (radians): the zone's x axis.
    pub yaw: f32,
    /// Size along its x (left–right) and z (near–far), metres.
    pub width: f32,
    pub depth: f32,
}

/// Margin around the controllers' spots, metres.
const MARGIN: f32 = 0.04;
/// A controller lying flat: its aim origin is about this high above the
/// desk.
const LYING_HEIGHT: f32 = 0.03;
/// Smallest width.
const MIN_SIDE: f32 = 0.15;
/// How far the window reaches from the desk's front edge, metres.
const DEPTH: f32 = 0.30;
/// The window starts this much nearer than the controllers' line.
const BEHIND_EDGE: f32 = 0.06;

impl Zone {
    /// From the two controllers lying along the desk's front edge (aim
    /// origins, STAGE space): that line is the window's near side and its
    /// angle; the window reaches `DEPTH` away from you (`forward`: roughly
    /// towards the monitors, only to tell which side is "away").
    pub fn from_edge(a: xr::Vector3f, b: xr::Vector3f, forward: xr::Vector3f) -> Self {
        let (dx, dz) = (b.x - a.x, b.z - a.z);
        let len = (dx * dx + dz * dz).sqrt();
        let r = if len > 1e-3 {
            (dx / len, dz / len)
        } else {
            (1.0, 0.0)
        };
        // Perpendicular to the edge, on the monitors' side.
        let mut f = (-r.1, r.0);
        if f.0 * forward.x + f.1 * forward.z < 0.0 {
            f = (-f.0, -f.1);
        }
        let width = (len + 2.0 * MARGIN).max(MIN_SIDE);
        let depth = DEPTH + BEHIND_EDGE;
        // From a bit behind the controllers (they lie on the edge) forward.
        let push = depth / 2.0 - BEHIND_EDGE;
        Zone {
            centre: xr::Vector3f {
                x: (a.x + b.x) / 2.0 + f.0 * push,
                y: a.y.min(b.y) - LYING_HEIGHT,
                z: (a.z + b.z) / 2.0 + f.1 * push,
            },
            // Rotating x (1,0,0) by yaw about +y gives (cos, 0, -sin) = r.
            yaw: (-r.1).atan2(r.0),
            width,
            depth,
        }
    }

    pub fn to_config(self) -> String {
        format!(
            "{:.4} {:.4} {:.4} {:.4} {:.4} {:.4}",
            self.centre.x, self.centre.y, self.centre.z, self.yaw, self.width, self.depth
        )
    }

    pub fn from_config(s: &str) -> Option<Self> {
        let v: Vec<f32> = s
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        let [x, y, z, yaw, width, depth] = v[..] else {
            return None;
        };
        Some(Zone {
            centre: xr::Vector3f { x, y, z },
            yaw,
            width,
            depth,
        })
    }

    fn pose(self) -> xr::Posef {
        let h = self.yaw / 2.0;
        xr::Posef {
            orientation: xr::Quaternionf {
                x: 0.0,
                y: h.sin(),
                z: 0.0,
                w: h.cos(),
            },
            position: self.centre,
        }
    }
}

/// The headset's cameras: the whole room (mixed reality) and the desk
/// window, on raw `XR_FB_passthrough` (the crate doesn't expose the
/// passthrough handle that geometry instances need).
pub struct Passthrough {
    fns: xr::raw::PassthroughFB,
    mesh_fns: Option<xr::raw::TriangleMeshFB>,
    handle: sys::PassthroughFB,
    session: sys::Session,
    /// Everything around (mixed reality).
    room: sys::PassthroughLayerFB,
    room_on: bool,
    /// Only on geometry: the desk window.
    projected: Option<sys::PassthroughLayerFB>,
    /// A 1 m × 1 m square on the floor plane, scaled to the zone.
    mesh: sys::TriangleMeshFB,
    shown: Option<(sys::GeometryInstanceFB, Zone)>,
}

fn check(what: &str, r: sys::Result) -> Res<()> {
    if r.into_raw() < 0 {
        Err(format!("{what}: {r:?}"))
    } else {
        Ok(())
    }
}

impl Passthrough {
    /// `room_on`: start with mixed reality.
    pub fn new(
        instance: &xr::Instance,
        session: &xr::Session<xr::OpenGlEs>,
        room_on: bool,
    ) -> Res<Self> {
        let fns = instance
            .exts()
            .fb_passthrough
            .ok_or("no XR_FB_passthrough")?;
        let s = session.as_raw();
        let mut handle = sys::PassthroughFB::NULL;
        let info = sys::PassthroughCreateInfoFB {
            ty: sys::PassthroughCreateInfoFB::TYPE,
            next: ptr::null(),
            flags: xr::PassthroughFlagsFB::IS_RUNNING_AT_CREATION,
        };
        check("create passthrough", unsafe {
            (fns.create_passthrough)(s, &info, &mut handle)
        })?;
        let layer = |purpose: xr::PassthroughLayerPurposeFB,
                     running: bool|
         -> Res<sys::PassthroughLayerFB> {
            let info = sys::PassthroughLayerCreateInfoFB {
                ty: sys::PassthroughLayerCreateInfoFB::TYPE,
                next: ptr::null(),
                passthrough: handle,
                flags: if running {
                    xr::PassthroughFlagsFB::IS_RUNNING_AT_CREATION
                } else {
                    xr::PassthroughFlagsFB::EMPTY
                },
                purpose,
            };
            let mut l = sys::PassthroughLayerFB::NULL;
            check("create passthrough layer", unsafe {
                (fns.create_passthrough_layer)(s, &info, &mut l)
            })?;
            Ok(l)
        };
        let room = layer(xr::PassthroughLayerPurposeFB::RECONSTRUCTION, room_on)?;
        // The desk window is optional: without triangle meshes, no window.
        let mesh_fns = instance.exts().fb_triangle_mesh;
        let mut mesh = sys::TriangleMeshFB::NULL;
        let projected = match mesh_fns {
            Some(m) => {
                let vertices = [
                    xr::Vector3f {
                        x: -0.5,
                        y: 0.0,
                        z: -0.5,
                    },
                    xr::Vector3f {
                        x: 0.5,
                        y: 0.0,
                        z: -0.5,
                    },
                    xr::Vector3f {
                        x: 0.5,
                        y: 0.0,
                        z: 0.5,
                    },
                    xr::Vector3f {
                        x: -0.5,
                        y: 0.0,
                        z: 0.5,
                    },
                ];
                let indices: [u32; 6] = [0, 2, 1, 0, 3, 2];
                let info = sys::TriangleMeshCreateInfoFB {
                    ty: sys::TriangleMeshCreateInfoFB::TYPE,
                    next: ptr::null(),
                    flags: sys::TriangleMeshFlagsFB::EMPTY,
                    winding_order: sys::WindingOrderFB::UNKNOWN,
                    vertex_count: vertices.len() as u32,
                    vertex_buffer: vertices.as_ptr(),
                    triangle_count: 2,
                    index_buffer: indices.as_ptr(),
                };
                check("create triangle mesh", unsafe {
                    (m.create_triangle_mesh)(s, &info, &mut mesh)
                })
                .and_then(|()| layer(xr::PassthroughLayerPurposeFB::PROJECTED, true))
                .inspect_err(|e| log::warn!("desk window unavailable: {e}"))
                .ok()
            }
            None => {
                log::info!("no XR_FB_triangle_mesh: no desk window");
                None
            }
        };
        Ok(Self {
            fns,
            mesh_fns,
            handle,
            session: s,
            room,
            room_on,
            projected,
            mesh,
            shown: None,
        })
    }

    /// The desk window can be shown.
    pub fn has_desk_window(&self) -> bool {
        self.projected.is_some()
    }

    /// Mixed reality on / off.
    pub fn set_room(&mut self, on: bool) -> Res<()> {
        if on == self.room_on {
            return Ok(());
        }
        let r = unsafe {
            if on {
                (self.fns.passthrough_layer_resume)(self.room)
            } else {
                (self.fns.passthrough_layer_pause)(self.room)
            }
        };
        check("passthrough toggle", r)?;
        self.room_on = on;
        Ok(())
    }

    /// Shows the desk window on `zone` (STAGE `space`), or none.
    pub fn set_desk(&mut self, space: &xr::Space, zone: Option<Zone>) -> Res<()> {
        let Some(layer) = self.projected else {
            return Ok(());
        };
        if self.shown.map(|(_, z)| z) == zone {
            return Ok(());
        }
        self.remove_desk();
        let Some(zone) = zone else {
            return Ok(());
        };
        let info = sys::GeometryInstanceCreateInfoFB {
            ty: sys::GeometryInstanceCreateInfoFB::TYPE,
            next: ptr::null(),
            layer,
            mesh: self.mesh,
            base_space: space.as_raw(),
            pose: zone.pose(),
            scale: xr::Vector3f {
                x: zone.width,
                y: 1.0,
                z: zone.depth,
            },
        };
        let mut instance = sys::GeometryInstanceFB::NULL;
        check("create geometry instance", unsafe {
            (self.fns.create_geometry_instance)(self.session, &info, &mut instance)
        })?;
        log::info!(
            "desk window {:.2} × {:.2} m at {:.2}, {:.2}, {:.2}",
            zone.width,
            zone.depth,
            zone.centre.x,
            zone.centre.y,
            zone.centre.z
        );
        self.shown = Some((instance, zone));
        Ok(())
    }

    fn remove_desk(&mut self) {
        if let Some((instance, _)) = self.shown.take() {
            unsafe { (self.fns.destroy_geometry_instance)(instance) };
        }
    }

    fn layer_struct(layer: sys::PassthroughLayerFB) -> sys::CompositionLayerPassthroughFB {
        sys::CompositionLayerPassthroughFB {
            ty: sys::CompositionLayerPassthroughFB::TYPE,
            next: ptr::null(),
            flags: xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA,
            space: sys::Space::NULL,
            layer_handle: layer,
        }
    }

    /// The layer to submit at the bottom: the room (mixed reality) or,
    /// without it, the desk window over the scenery.
    pub fn room_layer(&self) -> Option<sys::CompositionLayerPassthroughFB> {
        self.room_on.then(|| Self::layer_struct(self.room))
    }

    pub fn desk_layer(&self) -> Option<sys::CompositionLayerPassthroughFB> {
        self.projected
            .filter(|_| self.shown.is_some() && !self.room_on)
            .map(Self::layer_struct)
    }
}

impl Drop for Passthrough {
    fn drop(&mut self) {
        self.remove_desk();
        unsafe {
            if let Some(l) = self.projected {
                (self.fns.destroy_passthrough_layer)(l);
            }
            (self.fns.destroy_passthrough_layer)(self.room);
            if let Some(m) = self.mesh_fns
                && self.mesh != sys::TriangleMeshFB::NULL
            {
                (m.destroy_triangle_mesh)(self.mesh);
            }
            (self.fns.destroy_passthrough)(self.handle);
        }
    }
}
