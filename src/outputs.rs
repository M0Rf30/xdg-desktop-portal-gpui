//! The monitors and how the compositor lays them out, from the Wayland protocols every
//! compositor has: `wl_output` (connector, mode, scale, transform) and `zxdg_output_v1`
//! (logical position and size).
//!
//! [`list`] opens a short-lived connection of its own and blocks on its round trips, so call
//! it from [`crate::bridge::unblock`]. A caller that needs the `wl_output` objects on its own
//! connection matches them to these by [`Output::name`].

use std::io;

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_output::{self, Transform, WlOutput},
        wl_registry::WlRegistry,
    },
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

/// One monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// The connector (`eDP-1`), from `wl_output.name` or `zxdg_output_v1.name`.
    pub name: String,
    /// What the compositor calls the monitor (make, model, connector).
    pub description: String,
    /// Top-left corner in the compositor's logical space.
    pub x: i32,
    pub y: i32,
    /// Size in logical pixels (after scale and transform).
    pub width: i32,
    pub height: i32,
    /// Current mode in physical pixels, before the transform.
    pub physical_width: i32,
    pub physical_height: i32,
    /// `wl_output.scale`: the integer scale; [`Output::scale`] gives the fractional one.
    pub integer_scale: i32,
    pub transform: Transform,
}

impl Output {
    /// The effective scale: physical over logical width, which reflects fractional scales
    /// that `wl_output.scale` rounds up.
    pub fn scale(&self) -> f64 {
        let physical = if matches!(
            self.transform,
            Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
        ) {
            self.physical_height
        } else {
            self.physical_width
        };
        if self.width > 0 && physical > 0 {
            f64::from(physical) / f64::from(self.width)
        } else {
            f64::from(self.integer_scale.max(1))
        }
    }
}

/// The monitors in layout order (top to bottom, left to right).
pub fn list() -> io::Result<Vec<Output>> {
    let connection = Connection::connect_to_env().map_err(io::Error::other)?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&connection).map_err(io::Error::other)?;
    let qh = queue.handle();
    let mut state = State::default();
    for global in globals.contents().clone_list() {
        if global.interface == WlOutput::interface().name {
            let output: WlOutput = globals.registry().bind(
                global.name,
                global.version.min(4),
                &qh,
                state.outputs.len(),
            );
            state.outputs.push((output, Partial::default()));
        }
    }
    // Names (wl_output v4), modes and scales first, then the logical layout.
    queue.roundtrip(&mut state).map_err(io::Error::other)?;
    let manager = globals
        .bind::<ZxdgOutputManagerV1, _, _>(&qh, 1..=3, ())
        .ok();
    if let Some(manager) = &manager {
        for (index, (output, _)) in state.outputs.iter().enumerate() {
            manager.get_xdg_output(output, &qh, index);
        }
        queue.roundtrip(&mut state).map_err(io::Error::other)?;
    }
    let mut outputs: Vec<Output> = state
        .outputs
        .into_iter()
        .filter_map(|(output, partial)| {
            let done = partial.finish(manager.is_some());
            output.release_if_possible();
            done
        })
        .collect();
    outputs.sort_by(|a, b| (a.y, a.x, &a.name).cmp(&(b.y, b.x, &b.name)));
    Ok(outputs)
}

/// The bounding box of `outputs` in logical space: `(x, y, width, height)`.
pub fn bounds(outputs: &[Output]) -> Option<(i32, i32, i32, i32)> {
    let left = outputs.iter().map(|o| o.x).min()?;
    let top = outputs.iter().map(|o| o.y).min()?;
    let right = outputs.iter().map(|o| o.x + o.width).max()?;
    let bottom = outputs.iter().map(|o| o.y + o.height).max()?;
    Some((left, top, right - left, bottom - top))
}

trait Release {
    fn release_if_possible(&self);
}

impl Release for WlOutput {
    fn release_if_possible(&self) {
        if self.version() >= 3 {
            self.release();
        }
    }
}

/// What the events said so far about one output.
#[derive(Default)]
struct Partial {
    name: Option<String>,
    description: Option<String>,
    position: Option<(i32, i32)>,
    logical: Option<(i32, i32)>,
    mode: Option<(i32, i32)>,
    scale: i32,
    transform: Option<Transform>,
}

impl Partial {
    /// The output, when its connector and size are known. Without xdg-output, the logical
    /// size is derived from the mode, scale and transform, and the position is unknown (0, 0).
    fn finish(self, xdg: bool) -> Option<Output> {
        let transform = self.transform.unwrap_or(Transform::Normal);
        let (physical_width, physical_height) = self.mode?;
        let scale = self.scale.max(1);
        let (width, height) = match self.logical {
            Some(size) if xdg => size,
            _ => {
                let (w, h) = (physical_width / scale, physical_height / scale);
                if matches!(
                    transform,
                    Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
                ) {
                    (h, w)
                } else {
                    (w, h)
                }
            }
        };
        let name = self.name?;
        let (x, y) = self.position.unwrap_or((0, 0));
        Some(Output {
            description: self.description.unwrap_or_else(|| name.clone()),
            name,
            x,
            y,
            width,
            height,
            physical_width,
            physical_height,
            integer_scale: scale,
            transform,
        })
    }
}

#[derive(Default)]
struct State {
    outputs: Vec<(WlOutput, Partial)>,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, partial)) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => partial.name = Some(name),
            wl_output::Event::Description { description } => {
                partial.description = Some(description);
            }
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => partial.transform = Some(transform),
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(flags) = flags
                    && flags.contains(wl_output::Mode::Current)
                {
                    partial.mode = Some((width, height));
                }
            }
            wl_output::Event::Scale { factor } => partial.scale = factor,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, partial)) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => partial.position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                partial.logical = Some((width, height));
            }
            // wl_output v4 has the name too; xdg-output's covers older compositors.
            zxdg_output_v1::Event::Name { name } => {
                partial.name.get_or_insert(name);
            }
            zxdg_output_v1::Event::Description { description } => {
                partial.description.get_or_insert(description);
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn partial() -> Partial {
        Partial {
            name: Some("DP-1".into()),
            mode: Some((3840, 2160)),
            scale: 2,
            ..Partial::default()
        }
    }

    #[test]
    fn xdg_output_gives_the_logical_layout() {
        let output = Partial {
            position: Some((1920, 0)),
            logical: Some((2560, 1440)),
            ..partial()
        }
        .finish(true)
        .unwrap();
        assert_eq!(
            (output.x, output.y, output.width, output.height),
            (1920, 0, 2560, 1440)
        );
        assert_eq!(output.scale(), 1.5);
    }

    #[test]
    fn without_xdg_output_the_size_comes_from_mode_and_scale() {
        let rotated = Partial {
            transform: Some(Transform::_90),
            ..partial()
        }
        .finish(false)
        .unwrap();
        assert_eq!((rotated.width, rotated.height), (1080, 1920));
        assert_eq!(rotated.scale(), 2.0);
    }

    #[test]
    fn bounds_cover_every_output() {
        let a = partial().finish(false).unwrap();
        let b = Output {
            x: -1920,
            y: 200,
            ..a.clone()
        };
        assert_eq!(bounds(&[a, b]), Some((-1920, 0, 3840, 1280)));
    }
}
