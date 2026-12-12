//! Zones and pointer barriers: the geometry the InputCapture portal speaks, and where it puts
//! the thin surfaces that detect a barrier being crossed. No Wayland here.
//!
//! A [`Zone`] is one monitor in the compositor's logical space. A [`Barrier`] is a horizontal
//! or vertical line the app asks for, in the portal's convention: it lies on the top (for a
//! horizontal barrier) or left (for a vertical one) edge of its pixels and its end points are
//! inclusive, so on two zones of 1920×1080 at (0, 0) and (1920, 0) the right edge of the
//! second is `x1 = x2 = 3840, y1 = 0, y2 = 1079` and its bottom edge is `y1 = y2 = 1080,
//! x1 = 1920, x2 = 3839`. [`place`] accepts a barrier only when it is fully inside one zone
//! and on an edge of that zone that no other zone continues, and turns it into the [`Strip`]
//! of pixels along that edge just inside the zone, which is where the pointer is when it
//! crosses.

use std::collections::{HashMap, HashSet};

use crate::outputs::Output;

/// One monitor, in logical pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    /// The connector, which names the `wl_output` the zone's strips are created on.
    pub output: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Zone {
    /// The zone of `output`; `None` for a monitor with no area (one that is switched off).
    pub fn of(output: &Output) -> Option<Self> {
        let width = u32::try_from(output.width).ok().filter(|w| *w > 0)?;
        let height = u32::try_from(output.height).ok().filter(|h| *h > 0)?;
        Some(Self {
            output: output.name.clone(),
            x: output.x,
            y: output.y,
            width,
            height,
        })
    }

    /// The zones of `outputs`, in their order.
    pub fn all(outputs: &[Output]) -> Vec<Self> {
        outputs.iter().filter_map(Self::of).collect()
    }

    /// The first column right of the zone.
    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    /// The first row below the zone.
    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }
}

/// The zones a session sees and the id the portal calls this set of them.
///
/// The id starts at 1 and goes up by one on every change, never to 0, wrapping around as the
/// portal allows. An app that sets barriers must name the current id.
#[derive(Clone, Debug)]
pub struct ZoneSet {
    zones: Vec<Zone>,
    serial: u32,
}

impl ZoneSet {
    pub fn new(zones: Vec<Zone>) -> Self {
        Self { zones, serial: 1 }
    }

    pub fn zones(&self) -> &[Zone] {
        &self.zones
    }

    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// Takes `zones` as the current ones. When they differ from the previous set the id
    /// moves on and the old one, which `ZonesChanged` reports as invalidated, is returned.
    pub fn update(&mut self, zones: Vec<Zone>) -> Option<u32> {
        if self.zones == zones {
            return None;
        }
        let old = self.serial;
        self.zones = zones;
        self.serial = self.serial.checked_add(1).unwrap_or(1);
        Some(old)
    }

    /// The `a(uuii)` the portal returns: width, height, x offset, y offset.
    pub fn wire(&self) -> Vec<(u32, u32, i32, i32)> {
        self.zones
            .iter()
            .map(|z| (z.width, z.height, z.x, z.y))
            .collect()
    }
}

/// The smallest rectangle that holds every zone: what a compositor maps absolute pointer
/// motion onto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Bounds {
    /// `None` for no zones at all.
    pub fn of(zones: &[Zone]) -> Option<Self> {
        let left = zones.iter().map(|z| i64::from(z.x)).min()?;
        let top = zones.iter().map(|z| i64::from(z.y)).min()?;
        let right = zones.iter().map(Zone::right).max()?;
        let bottom = zones.iter().map(Zone::bottom).max()?;
        Some(Self {
            x: i32::try_from(left).ok()?,
            y: i32::try_from(top).ok()?,
            width: u32::try_from(right - left).ok()?,
            height: u32::try_from(bottom - top).ok()?,
        })
    }
}

/// A barrier as the app sets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Barrier {
    pub id: u32,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

/// The side of its zone a barrier is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Why a barrier was refused. The later reasons are the more telling: [`place`] reports the
/// latest one any zone gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Refusal {
    /// The id is 0, or another barrier of the same call has it.
    BadId,
    /// Neither horizontal nor vertical: diagonal, or a single point.
    NotALine,
    /// Not inside a single zone.
    NotInOneZone,
    /// Inside a zone, but not on an edge of it.
    NotOnAnEdge,
    /// On an edge that another zone continues, wholly or in part.
    NotOnTheOutside,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refusal::BadId => "the id is zero or used twice",
            Refusal::NotALine => "it is neither horizontal nor vertical, or has no length",
            Refusal::NotInOneZone => "it is not inside a single zone",
            Refusal::NotOnAnEdge => "it is not on the edge of a zone",
            Refusal::NotOnTheOutside => "it is on an edge that another zone continues",
        })
    }
}

/// The pixels along a zone's edge that detect a barrier being crossed: a rectangle one pixel
/// thick, inside the zone, in logical space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Strip {
    pub barrier_id: u32,
    /// The connector of the zone it is in.
    pub output: String,
    pub edge: Edge,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Where the zone starts, so that the strip can be placed relative to its output.
    pub zone: (i32, i32),
}

impl Strip {
    /// The strip's position relative to the top-left corner of its output.
    pub fn offset(&self) -> (i32, i32) {
        (self.x - self.zone.0, self.y - self.zone.1)
    }
}

/// Whether the rectangle `[x, x + width) × [y, y + height)` of pixels touches any zone.
fn covered(zones: &[Zone], x: i64, y: i64, width: i64, height: i64) -> bool {
    zones.iter().any(|z| {
        x < z.right() && x + width > i64::from(z.x) && y < z.bottom() && y + height > i64::from(z.y)
    })
}

/// Turns `barrier` into the strip that detects it, or says why it cannot be.
pub fn place(barrier: &Barrier, zones: &[Zone]) -> Result<Strip, Refusal> {
    if barrier.id == 0 {
        return Err(Refusal::BadId);
    }
    let (x1, x2) = (
        i64::from(barrier.x1.min(barrier.x2)),
        i64::from(barrier.x1.max(barrier.x2)),
    );
    let (y1, y2) = (
        i64::from(barrier.y1.min(barrier.y2)),
        i64::from(barrier.y1.max(barrier.y2)),
    );
    let vertical = x1 == x2 && y1 != y2;
    let horizontal = y1 == y2 && x1 != x2;
    if !vertical && !horizontal {
        return Err(Refusal::NotALine);
    }
    // The pixels the barrier spans along its length, and the line it lies on across.
    let (along, line) = if vertical {
        ((y1, y2), x1)
    } else {
        ((x1, x2), y1)
    };

    let mut reason = Refusal::NotInOneZone;
    for zone in zones {
        // The zone's extent along the barrier, its extent across it (the lines it spans,
        // both boundaries included), and the edges that are on those boundaries.
        let (start, end, across, edges) = if vertical {
            (
                i64::from(zone.y),
                zone.bottom() - 1,
                (i64::from(zone.x), zone.right()),
                [(Edge::Left, i64::from(zone.x)), (Edge::Right, zone.right())],
            )
        } else {
            (
                i64::from(zone.x),
                zone.right() - 1,
                (i64::from(zone.y), zone.bottom()),
                [
                    (Edge::Top, i64::from(zone.y)),
                    (Edge::Bottom, zone.bottom()),
                ],
            )
        };
        if along.0 < start || along.1 > end || line < across.0 || line > across.1 {
            continue;
        }
        reason = reason.max(Refusal::NotOnAnEdge);
        for (edge, at) in edges {
            if line != at {
                continue;
            }
            // The pixels just outside the zone along the barrier must be nobody's.
            let outside = match edge {
                Edge::Left | Edge::Top => at - 1,
                Edge::Right | Edge::Bottom => at,
            };
            let length = along.1 - along.0 + 1;
            let blocked = if vertical {
                covered(zones, outside, along.0, 1, length)
            } else {
                covered(zones, along.0, outside, length, 1)
            };
            if blocked {
                reason = reason.max(Refusal::NotOnTheOutside);
                continue;
            }
            let (x, y, width, height) = match edge {
                Edge::Left => (i64::from(zone.x), along.0, 1, length),
                Edge::Right => (zone.right() - 1, along.0, 1, length),
                Edge::Top => (along.0, i64::from(zone.y), length, 1),
                Edge::Bottom => (along.0, zone.bottom() - 1, length, 1),
            };
            return Ok(Strip {
                barrier_id: barrier.id,
                output: zone.output.clone(),
                edge,
                // Inside the zone, so inside i32.
                x: x as i32,
                y: y as i32,
                width: width as u32,
                height: height as u32,
                zone: (zone.x, zone.y),
            });
        }
    }
    Err(reason)
}

/// Places every barrier of one `SetPointerBarriers` call: the strips of those that are fine,
/// and the ids of those that are not. An id given twice fails every time it is given, so the
/// app can tell which barrier the id in `failed_barriers` meant.
pub fn place_all(barriers: &[Barrier], zones: &[Zone]) -> (Vec<Strip>, Vec<u32>) {
    let mut strips = Vec::new();
    let mut failed = Vec::new();
    let mut uses: HashMap<u32, usize> = HashMap::new();
    for barrier in barriers {
        *uses.entry(barrier.id).or_default() += 1;
    }
    let mut reported = HashSet::new();
    for barrier in barriers {
        let placed = if uses[&barrier.id] > 1 {
            Err(Refusal::BadId)
        } else {
            place(barrier, zones)
        };
        match placed {
            Ok(strip) => strips.push(strip),
            Err(reason) => {
                log::debug!("pointer barrier {} refused: {reason}", barrier.id);
                if reported.insert(barrier.id) {
                    failed.push(barrier.id);
                }
            }
        }
    }
    (strips, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(output: &str, x: i32, y: i32, width: u32, height: u32) -> Zone {
        Zone {
            output: output.into(),
            x,
            y,
            width,
            height,
        }
    }

    fn barrier(id: u32, x1: i32, y1: i32, x2: i32, y2: i32) -> Barrier {
        Barrier { id, x1, y1, x2, y2 }
    }

    /// Two monitors side by side, the portal's own example.
    fn dual() -> Vec<Zone> {
        vec![zone("L", 0, 0, 1920, 1080), zone("R", 1920, 0, 1920, 1080)]
    }

    fn rect(strip: &Strip) -> (i32, i32, u32, u32) {
        (strip.x, strip.y, strip.width, strip.height)
    }

    #[test]
    fn the_documented_edges_of_two_monitors_are_accepted() {
        let zones = dual();
        let cases = [
            // top of the left screen
            (barrier(1, 0, 0, 1919, 0), "L", Edge::Top, (0, 0, 1920, 1)),
            // bottom of the left screen
            (
                barrier(2, 0, 1080, 1919, 1080),
                "L",
                Edge::Bottom,
                (0, 1079, 1920, 1),
            ),
            // top of the right screen
            (
                barrier(3, 1920, 0, 3839, 0),
                "R",
                Edge::Top,
                (1920, 0, 1920, 1),
            ),
            // left of the left screen
            (barrier(4, 0, 0, 0, 1079), "L", Edge::Left, (0, 0, 1, 1080)),
            // right of the right screen: the strip is the last column of pixels
            (
                barrier(5, 3840, 0, 3840, 1079),
                "R",
                Edge::Right,
                (3839, 0, 1, 1080),
            ),
        ];
        for (b, output, edge, expected) in cases {
            let strip = place(&b, &zones).unwrap_or_else(|e| panic!("{b:?}: {e}"));
            assert_eq!(strip.output, output, "{b:?}");
            assert_eq!(strip.edge, edge, "{b:?}");
            assert_eq!(rect(&strip), expected, "{b:?}");
            assert_eq!(strip.barrier_id, b.id);
        }
    }

    #[test]
    fn the_seam_between_two_monitors_is_interior() {
        let zones = dual();
        // Right edge of the left screen and left edge of the right one are the same line.
        assert_eq!(
            place(&barrier(1, 1920, 0, 1920, 1079), &zones),
            Err(Refusal::NotOnTheOutside)
        );
        // Part of the seam is interior too.
        assert_eq!(
            place(&barrier(2, 1920, 500, 1920, 600), &zones),
            Err(Refusal::NotOnTheOutside)
        );
    }

    #[test]
    fn a_barrier_inside_a_zone_is_refused() {
        let zones = dual();
        assert_eq!(
            place(&barrier(1, 500, 0, 500, 1079), &zones),
            Err(Refusal::NotOnAnEdge)
        );
        assert_eq!(
            place(&barrier(2, 0, 540, 1919, 540), &zones),
            Err(Refusal::NotOnAnEdge)
        );
    }

    #[test]
    fn degenerate_barriers_are_refused() {
        let zones = dual();
        // A point, a diagonal, and the id zero.
        assert_eq!(
            place(&barrier(1, 0, 0, 0, 0), &zones),
            Err(Refusal::NotALine)
        );
        assert_eq!(
            place(&barrier(2, 0, 0, 10, 10), &zones),
            Err(Refusal::NotALine)
        );
        assert_eq!(
            place(&barrier(0, 0, 0, 1919, 0), &zones),
            Err(Refusal::BadId)
        );
    }

    #[test]
    fn a_barrier_must_stay_inside_one_zone() {
        let zones = dual();
        // The whole top of both screens at once, and one that runs off the layout.
        assert_eq!(
            place(&barrier(1, 0, 0, 3839, 0), &zones),
            Err(Refusal::NotInOneZone)
        );
        assert_eq!(
            place(&barrier(2, 0, 0, 0, 1080), &zones),
            Err(Refusal::NotInOneZone)
        );
        assert_eq!(
            place(&barrier(3, -5, 0, -5, 10), &zones),
            Err(Refusal::NotInOneZone)
        );
    }

    #[test]
    fn end_points_may_come_in_either_order() {
        let zones = dual();
        let strip = place(&barrier(1, 1919, 0, 0, 0), &zones).expect("a top edge");
        assert_eq!(rect(&strip), (0, 0, 1920, 1));
    }

    #[test]
    fn negative_offsets_and_stepped_layouts() {
        // A small monitor left of and above the main one, as in a stacked setup.
        let zones = vec![
            zone("small", -1280, -720, 1280, 720),
            zone("main", 0, 0, 1920, 1080),
        ];
        // The small monitor touches the main one only at a corner: all its edges are outside.
        let top = place(&barrier(1, -1280, -720, -1, -720), &zones).expect("top");
        assert_eq!((top.output.as_str(), top.edge), ("small", Edge::Top));
        assert_eq!(top.offset(), (0, 0));
        let right = place(&barrier(2, 0, -720, 0, -1), &zones).expect("right of the small one");
        assert_eq!((right.output.as_str(), right.edge), ("small", Edge::Right));
        assert_eq!(rect(&right), (-1, -720, 1, 720));
        assert_eq!(right.offset(), (1279, 0));
        // The main monitor's left edge is free here, at the corner's side.
        assert!(place(&barrier(3, 0, 0, 0, 1079), &zones).is_ok());

        // Stacked on top of each other: the seam is interior.
        let stacked = vec![
            zone("up", 0, -1080, 1920, 1080),
            zone("down", 0, 0, 1920, 1080),
        ];
        assert_eq!(
            place(&barrier(4, 0, 0, 1919, 0), &stacked),
            Err(Refusal::NotOnTheOutside)
        );
        let up = place(&barrier(5, 0, -1080, 1919, -1080), &stacked).expect("top of the upper");
        assert_eq!(up.output, "up");
    }

    #[test]
    fn a_taller_monitor_has_an_outer_stretch_on_its_shared_edge() {
        let zones = vec![
            zone("tall", 0, 0, 1920, 1080),
            zone("short", 1920, 0, 1280, 720),
        ];
        // Rows 720..=1079 of the seam have nothing beside them.
        let outer = place(&barrier(1, 1920, 720, 1920, 1079), &zones).expect("the outer stretch");
        assert_eq!((outer.output.as_str(), outer.edge), ("tall", Edge::Right));
        assert_eq!(rect(&outer), (1919, 720, 1, 360));
        assert_eq!(outer.offset(), (1919, 720));
        assert_eq!(
            place(&barrier(2, 1920, 700, 1920, 1079), &zones),
            Err(Refusal::NotOnTheOutside)
        );
        // The shorter monitor's bottom edge is outside, though a taller one is beside it.
        assert!(place(&barrier(3, 1920, 720, 3199, 720), &zones).is_ok());
    }

    #[test]
    fn failed_ids_are_reported_and_good_barriers_kept() {
        let zones = dual();
        let barriers = [
            barrier(1, 0, 0, 1919, 0),
            barrier(2, 1920, 0, 1920, 1079),
            barrier(3, 0, 0, 0, 1079),
            barrier(0, 0, 1080, 1919, 1080),
        ];
        let (strips, failed) = place_all(&barriers, &zones);
        assert_eq!(
            strips.iter().map(|s| s.barrier_id).collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(failed, [2, 0]);
    }

    #[test]
    fn an_id_given_twice_fails_everywhere() {
        let zones = dual();
        let barriers = [barrier(7, 0, 0, 1919, 0), barrier(7, 0, 0, 0, 1079)];
        let (strips, failed) = place_all(&barriers, &zones);
        assert!(strips.is_empty());
        assert_eq!(failed, [7]);
    }

    #[test]
    fn zones_come_from_monitors_that_have_an_area() {
        let zone_of = |w, h| {
            Zone::of(&Output {
                name: "X".into(),
                description: String::new(),
                x: 10,
                y: -20,
                width: w,
                height: h,
                physical_width: 0,
                physical_height: 0,
                integer_scale: 1,
                transform: wayland_client::protocol::wl_output::Transform::Normal,
            })
        };
        assert_eq!(zone_of(800, 600), Some(zone("X", 10, -20, 800, 600)));
        assert_eq!(zone_of(0, 600), None);
        assert_eq!(zone_of(800, -1), None);
    }

    #[test]
    fn the_zone_set_id_moves_on_only_when_the_zones_change() {
        let mut set = ZoneSet::new(dual());
        assert_eq!(set.serial(), 1);
        assert_eq!(set.update(dual()), None);
        assert_eq!(set.serial(), 1);

        let single = vec![zone("L", 0, 0, 1920, 1080)];
        assert_eq!(set.update(single.clone()), Some(1));
        assert_eq!(set.serial(), 2);
        assert_eq!(set.zones(), single);
        // A move is a change as well.
        assert_eq!(set.update(vec![zone("L", 5, 0, 1920, 1080)]), Some(2));
        assert_eq!(set.serial(), 3);
    }

    #[test]
    fn the_zone_set_id_wraps_past_zero() {
        let mut set = ZoneSet::new(Vec::new());
        set.serial = u32::MAX;
        assert_eq!(set.update(dual()), Some(u32::MAX));
        assert_eq!(set.serial(), 1);
    }

    #[test]
    fn the_bounds_hold_every_zone_including_those_at_negative_offsets() {
        let zones = vec![
            zone("small", -1280, -720, 1280, 720),
            zone("main", 0, 0, 1920, 1080),
        ];
        assert_eq!(
            Bounds::of(&zones),
            Some(Bounds {
                x: -1280,
                y: -720,
                width: 3200,
                height: 1800
            })
        );
        assert_eq!(Bounds::of(&[]), None);
    }

    #[test]
    fn zones_are_sent_as_width_height_x_y() {
        let set = ZoneSet::new(vec![zone("A", -100, 50, 800, 600)]);
        assert_eq!(set.wire(), [(800, 600, -100, 50)]);
    }
}
