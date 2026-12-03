//! Monitors on an arc around the user (TZ §7.3): same left-to-right order
//! as in the compositor layout, so the cursor crosses between them where you
//! expect; the group centred in front of you, each panel facing you.

use headset_workspaces_protocol::MonitorId;
use openxr as xr;

/// Where the arc is centred: head position and look direction at recenter.
#[derive(Debug, Clone, Copy)]
pub struct Anchor {
    pub position: xr::Vector3f,
    /// Radians about +Y; 0 = −Z, positive = left.
    pub yaw: f32,
}

/// One monitor to place.
#[derive(Debug, Clone, Copy)]
pub struct Panel {
    pub id: MonitorId,
    /// Left edge in the compositor layout (orders the arc).
    pub layout_x: i32,
    /// Logical width (pixels / scale): panels keep the same logical pixels
    /// per metre, so text is the same size on every monitor.
    pub logical_width: f32,
    /// height / width of the picture.
    pub aspect: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct Placed {
    pub id: MonitorId,
    pub pose: xr::Posef,
    pub size: xr::Extent2Df,
    /// Absolute yaw of the panel centre.
    pub yaw: f32,
}

/// How the panels sit on the arc.
#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    /// Physical width of a 1920-logical-px monitor, metres.
    pub width_1080p: f32,
    /// Distance from the head to each panel's centre, metres.
    pub distance: f32,
    /// Curvature radius of the panels, metres; 0 = flat.
    pub curve: f32,
    /// Gap between neighbouring panels, radians.
    pub gap: f32,
}

/// Half the angle a panel of width `w` covers as seen from the head. A
/// curved panel bends its edges towards you, so it covers more than a flat
/// one of the same width — neighbours would overlap otherwise.
fn half_angle(w: f32, g: &Geometry) -> f32 {
    if g.curve <= 0.0 {
        return (w / 2.0 / g.distance).atan();
    }
    // Head at the origin looking along −Z; the cylinder axis sits `curve`
    // behind the panel centre, i.e. at z = curve − distance.
    let phi = w / 2.0 / g.curve; // half of the panel's arc
    let (x, z) = (
        g.curve * phi.sin(),
        g.curve * phi.cos() - (g.curve - g.distance),
    );
    x.atan2(z)
}

pub fn arrange(anchor: Anchor, panels: &[Panel], g: &Geometry) -> Vec<Placed> {
    let (width_1080p, radius) = (g.width_1080p, g.distance);
    let mut panels = panels.to_vec();
    panels.sort_by_key(|p| p.layout_x);
    let widths: Vec<f32> = panels
        .iter()
        .map(|p| width_1080p * p.logical_width / 1920.0)
        .collect();
    let angles: Vec<f32> = widths.iter().map(|&w| 2.0 * half_angle(w, g)).collect();
    // Left to right, then the whole group centred on the look direction:
    // with 3 monitors the middle one is straight ahead, with 2 you look
    // between them, with mixed widths the group as a whole is centred.
    let mut offsets = vec![0.0f32; panels.len()];
    for i in 1..panels.len() {
        offsets[i] = offsets[i - 1] - (angles[i - 1] / 2.0 + g.gap + angles[i] / 2.0); // next one to the right
    }
    if let (Some(first), Some(last)) = (offsets.first().copied(), offsets.last().copied()) {
        let left_edge = first + angles[0] / 2.0;
        let right_edge = last - angles[angles.len() - 1] / 2.0;
        let middle = (left_edge + right_edge) / 2.0;
        offsets.iter_mut().for_each(|o| *o -= middle);
    }
    panels
        .iter()
        .zip(widths.iter().zip(&offsets))
        .map(|(p, (&w, &off))| {
            let yaw = anchor.yaw + off;
            Placed {
                id: p.id,
                pose: xr::Posef {
                    orientation: xr::Quaternionf {
                        x: 0.0,
                        y: (yaw / 2.0).sin(),
                        z: 0.0,
                        w: (yaw / 2.0).cos(),
                    },
                    position: xr::Vector3f {
                        x: anchor.position.x - yaw.sin() * radius,
                        y: anchor.position.y,
                        z: anchor.position.z - yaw.cos() * radius,
                    },
                },
                size: xr::Extent2Df {
                    width: w,
                    height: w * p.aspect,
                },
                yaw,
            }
        })
        .collect()
}

/// The panel closest to where the head is turned.
pub fn looked_at(placed: &[Placed], head_yaw: f32) -> Option<MonitorId> {
    let diff = |a: f32| {
        let d = (a - head_yaw).rem_euclid(std::f32::consts::TAU);
        d.min(std::f32::consts::TAU - d)
    };
    placed
        .iter()
        .min_by(|a, b| diff(a.yaw).total_cmp(&diff(b.yaw)))
        .map(|p| p.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curved_panel_covers_more_than_flat() {
        let flat = Geometry {
            width_1080p: 1.6,
            distance: 1.5,
            curve: 0.0,
            gap: 0.0,
        };
        let curved = Geometry { curve: 2.0, ..flat };
        assert!(half_angle(1.6, &curved) > half_angle(1.6, &flat));
        // a huge radius is practically flat
        let almost_flat = Geometry { curve: 1e4, ..flat };
        assert!((half_angle(1.6, &almost_flat) - half_angle(1.6, &flat)).abs() < 1e-3);
    }

    fn panel(id: u8, x: i32) -> Panel {
        Panel {
            id: MonitorId(id),
            layout_x: x,
            logical_width: 1920.0,
            aspect: 9.0 / 16.0,
        }
    }

    #[test]
    fn group_is_centred() {
        let g = Geometry {
            width_1080p: 1.6,
            distance: 1.5,
            curve: 2.0,
            gap: 0.05,
        };
        let a = Anchor {
            position: xr::Vector3f::default(),
            yaw: 0.0,
        };
        // 3 monitors: the middle one straight ahead
        let p = arrange(a, &[panel(2, 0), panel(0, 1920), panel(1, 3840)], &g);
        let mid = p.iter().find(|p| p.id == MonitorId(0)).unwrap();
        assert!(mid.yaw.abs() < 1e-5);
        // 2 monitors: symmetric around straight ahead
        let p = arrange(a, &[panel(0, 0), panel(1, 1920)], &g);
        assert!((p[0].yaw + p[1].yaw).abs() < 1e-5 && p[0].yaw > 0.0);
    }
}
