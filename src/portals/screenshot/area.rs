//! Picking an area: a full-screen picture of the output is shown in an overlay window, the
//! user drags a rectangle over it, and the picture is cropped to that rectangle.
//!
//! niri has an area picker of its own (`screenshot` action), but nothing tells the caller
//! when the user cancels it: it sends `ScreenshotCaptured` on success and no event at all
//! on Escape, so a portal request could only wait for a timeout. Drawing the selection here
//! makes cancelling an ordinary answer, and Close from the frontend closes the overlay.
//!
//! The overlay is a layer-shell surface over the focused output, the output niri's
//! screenshot actions and layer surfaces without an output both pick, so the picture and the
//! overlay always show the same screen. The selection is kept as fractions of the overlay,
//! which makes the crop independent of the output's scale.

use std::{
    fs::File,
    io::{self, BufReader, BufWriter},
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    Context, FocusHandle, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, Styled, StyledImage,
    Window, div, img, px, rgba,
};

use crate::{
    bridge::Ui,
    dialog::{self, Cancel, Reply},
    theme::Theme,
};

/// Smallest side, in logical pixels, a selection must have to count; a click or a twitch of
/// the mouse is not an area.
const MIN_SIDE: f32 = 4.0;

/// How far the overlay darkens what is outside the selection.
const DIM: u32 = 0x0000_0099;

/// The selected rectangle as fractions (0 to 1) of the screen's width and height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// Shows `picture` full screen and returns what the user selected; `None` when they pressed
/// Escape, the request was closed, or the overlay could not be opened.
pub async fn select(ui: &Ui, picture: PathBuf) -> Option<Region> {
    dialog::show(
        ui,
        dialog::Options::new(rust_i18n::t!("screenshot.title").into_owned(), 0.0, 0.0).overlay(),
        move |reply, window, cx| Overlay::new(picture.into(), reply, window, cx),
    )
    .await
}

// The overlay

struct Overlay {
    focus: FocusHandle,
    picture: Arc<Path>,
    /// Where the drag started and where the pointer is now.
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
    reply: Reply<Region>,
}

impl Overlay {
    fn new(
        picture: Arc<Path>,
        reply: Reply<Region>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            picture,
            drag: None,
            reply,
        }
    }

    fn press(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.drag = Some((event.position, event.position));
        cx.notify();
    }

    fn drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if let Some((_, end)) = &mut self.drag {
            *end = event.position;
            cx.notify();
        }
    }

    /// Releasing the button answers when the rectangle is big enough, like niri's own
    /// picker; otherwise the drag is dropped and the user tries again.
    fn release(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((start, _)) = self.drag.take() else {
            return;
        };
        let size = window.viewport_size();
        let side = px(MIN_SIDE);
        if (event.position.x - start.x).abs() >= side && (event.position.y - start.y).abs() >= side
        {
            let region = region(start, event.position, size.width, size.height);
            self.reply.send(region, window);
        } else {
            cx.notify();
        }
    }
}

/// The rectangle between two corners as fractions of a `width` by `height` screen, clamped
/// to it: a drag may end outside the window.
fn region(a: Point<Pixels>, b: Point<Pixels>, width: Pixels, height: Pixels) -> Region {
    let fraction = |v: Pixels, total: Pixels| (f32::from(v) / f32::from(total)).clamp(0.0, 1.0);
    let (ax, bx) = (fraction(a.x, width), fraction(b.x, width));
    let (ay, by) = (fraction(a.y, height), fraction(b.y, height));
    Region {
        left: ax.min(bx),
        top: ay.min(by),
        right: ax.max(bx),
        bottom: ay.max(by),
    }
}

impl Render for Overlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let size = window.viewport_size();
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let selected = self
            .drag
            .map(|(a, b)| region(a, b, size.width, size.height));

        // The four dark bands around the selection, or one over everything without it.
        let band = |left: f32, top: f32, w: f32, h: f32| {
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(w))
                .h(px(h))
                .bg(rgba(DIM))
        };
        let mut shade = div().absolute().size_full();
        let mut hint = rust_i18n::t!("screenshot.area_hint").into_owned();
        match selected {
            Some(r) => {
                let (l, tp) = (r.left * width, r.top * height);
                let (rt, b) = (r.right * width, r.bottom * height);
                shade = shade
                    .child(band(0.0, 0.0, width, tp))
                    .child(band(0.0, b, width, height - b))
                    .child(band(0.0, tp, l, b - tp))
                    .child(band(rt, tp, width - rt, b - tp))
                    .child(
                        div()
                            .absolute()
                            .left(px(l))
                            .top(px(tp))
                            .w(px(rt - l))
                            .h(px(b - tp))
                            .border_1()
                            .border_color(t.accent),
                    );
                let scale = window.scale_factor();
                hint = rust_i18n::t!(
                    "screenshot.area_size",
                    w = ((rt - l) * scale).round() as u32,
                    h = ((b - tp) * scale).round() as u32
                )
                .into_owned();
            }
            None => shade = shade.child(band(0.0, 0.0, width, height)),
        }

        div()
            .key_context(dialog::KEY_CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .bg(rgba(0x0000_00ff))
            .cursor_crosshair()
            .font_family(t.font_family())
            .text_sm()
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event, _, cx| this.press(event, cx)),
            )
            .on_mouse_move(cx.listener(|this, event, _, cx| this.drag(event, cx)))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event, window, cx| this.release(event, window, cx)),
            )
            .child(
                img(self.picture.clone())
                    .absolute()
                    .size_full()
                    .object_fit(gpui::ObjectFit::Fill),
            )
            .child(shade)
            .child(
                div()
                    .absolute()
                    .top(px(24.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(t.surface)
                            .border_1()
                            .border_color(t.border)
                            .text_color(t.fg)
                            .child(hint),
                    ),
            )
    }
}

// Cropping

/// The pixel rectangle `(x, y, width, height)` of a `width` by `height` picture that
/// `region` covers, at least one pixel in each direction and inside the picture.
fn pixel_rect(region: Region, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let span = |from: f32, to: f32, total: u32| {
        let start = ((from * total as f32).round() as u32).min(total.saturating_sub(1));
        let end = ((to * total as f32).round() as u32).clamp(start + 1, total);
        (start, end - start)
    };
    let (x, w) = span(region.left, region.right, width);
    let (y, h) = span(region.top, region.bottom, height);
    (x, y, w, h)
}

/// The rows of an RGBA picture `width` pixels wide that fall in the rectangle.
fn crop_rgba(data: &[u8], width: u32, (x, y, w, h): (u32, u32, u32, u32)) -> Vec<u8> {
    let stride = width as usize * 4;
    let (x, w) = (x as usize * 4, w as usize * 4);
    let mut out = Vec::with_capacity(w * h as usize);
    for row in y as usize..(y + h) as usize {
        let start = row * stride + x;
        out.extend_from_slice(&data[start..start + w]);
    }
    out
}

/// Replaces the PNG at `path` (as niri writes it: 8-bit RGBA) with its `region`. The new
/// file is written beside it and renamed over it, so a failure leaves the picture as it was.
pub fn crop(path: &Path, region: Region) -> io::Result<()> {
    let mut reader = png::Decoder::new(BufReader::new(File::open(path)?))
        .read_info()
        .map_err(io::Error::other)?;
    if reader.output_color_type() != (png::ColorType::Rgba, png::BitDepth::Eight) {
        return Err(io::Error::other("the screenshot is not an 8-bit RGBA PNG"));
    }
    let mut data = vec![
        0;
        reader
            .output_buffer_size()
            .ok_or_else(|| io::Error::other("huge"))?
    ];
    let frame = reader.next_frame(&mut data).map_err(io::Error::other)?;
    let rect = pixel_rect(region, frame.width, frame.height);
    let cropped = crop_rgba(&data, frame.width, rect);

    let partial = path.with_extension("png.part");
    let written = (|| {
        let mut encoder =
            png::Encoder::new(BufWriter::new(File::create(&partial)?), rect.2, rect.3);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(io::Error::other)?;
        writer
            .write_image_data(&cropped)
            .map_err(io::Error::other)?;
        writer.finish().map_err(io::Error::other)?;
        std::fs::rename(&partial, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::point;

    fn region_of(left: f32, top: f32, right: f32, bottom: f32) -> Region {
        Region {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn drag_in_any_direction_gives_the_same_region() {
        let (w, h) = (px(200.0), px(100.0));
        let down_right = region(point(px(50.0), px(25.0)), point(px(150.0), px(75.0)), w, h);
        let up_left = region(point(px(150.0), px(75.0)), point(px(50.0), px(25.0)), w, h);
        assert_eq!(down_right, up_left);
        assert_eq!(down_right, region_of(0.25, 0.25, 0.75, 0.75));
    }

    #[test]
    fn drag_ending_outside_the_screen_is_clamped() {
        let r = region(
            point(px(100.0), px(50.0)),
            point(px(-30.0), px(400.0)),
            px(200.0),
            px(100.0),
        );
        assert_eq!(r, region_of(0.0, 0.5, 0.5, 1.0));
    }

    #[test]
    fn region_maps_to_pixels_of_the_picture() {
        // A 1.25 scaled 1536x864 output is captured at 1920x1080.
        assert_eq!(
            pixel_rect(region_of(0.25, 0.5, 0.75, 1.0), 1920, 1080),
            (480, 540, 960, 540)
        );
        assert_eq!(
            pixel_rect(region_of(0.0, 0.0, 1.0, 1.0), 1920, 1080),
            (0, 0, 1920, 1080)
        );
    }

    #[test]
    fn region_is_never_empty_or_outside_the_picture() {
        assert_eq!(
            pixel_rect(region_of(0.5, 0.5, 0.5, 0.5), 10, 10),
            (5, 5, 1, 1)
        );
        assert_eq!(
            pixel_rect(region_of(1.0, 1.0, 1.0, 1.0), 10, 10),
            (9, 9, 1, 1)
        );
    }

    #[test]
    fn crop_keeps_the_rows_and_columns_inside() {
        // 3x2 picture, each pixel's four bytes are its index.
        let data: Vec<u8> = (0..6u8).flat_map(|p| [p; 4]).collect();
        assert_eq!(
            crop_rgba(&data, 3, (1, 0, 2, 2)),
            [1, 1, 1, 1, 2, 2, 2, 2, 4, 4, 4, 4, 5, 5, 5, 5]
        );
    }

    #[test]
    fn cropping_a_file_rewrites_it_smaller() {
        let dir = std::env::temp_dir().join(format!("xdpg-crop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        let mut encoder = png::Encoder::new(File::create(&path).unwrap(), 4, 4);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let pixels: Vec<u8> = (0..16u8).flat_map(|p| [p, 0, 0, 255]).collect();
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&pixels)
            .unwrap();

        crop(&path, region_of(0.25, 0.25, 0.75, 0.75)).unwrap();

        let mut reader = png::Decoder::new(BufReader::new(File::open(&path).unwrap()))
            .read_info()
            .unwrap();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut data).unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        let reds: Vec<u8> = data.chunks(4).map(|p| p[0]).collect();
        assert_eq!(reds, [5, 6, 9, 10]);
        assert!(!path.with_extension("png.part").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
