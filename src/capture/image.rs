//! Pictures made of captured frames: one frame as a plain RGBA image the way the user sees
//! it, and the whole desktop as one image.
//!
//! A frame is a buffer in a `wl_shm` layout, possibly bottom-up and in the output's own
//! orientation. [`Image::from_frame`] turns it into 8-bit RGBA with straight alpha, top-down,
//! upright. [`compose`] puts the pictures of every output at their places in the compositor's
//! logical layout, like `grim` does: the canvas has the resolution of the output with the
//! highest scale, and the pictures of the other outputs are scaled up to it.

use std::{
    fs::File,
    io::{self, BufWriter},
    path::Path,
};

use wayland_client::protocol::wl_output::Transform;

use super::{Format, FrameInfo, Session, Source};
use crate::outputs::{self, Output};

/// An 8-bit RGBA picture, straight alpha, rows top-down with no padding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The transform that undoes `transform`, in `wl_output.transform`'s terms: rotations turn the
/// other way, flips (which are their own inverse, rotation included) stay.
pub fn inverse(transform: Transform) -> Transform {
    match transform {
        Transform::_90 => Transform::_270,
        Transform::_270 => Transform::_90,
        other => other,
    }
}

/// Whether `transform` turns a picture by a quarter, swapping its width and height.
fn swaps_axes(transform: Transform) -> bool {
    matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    )
}

/// Where the pixel at `(dx, dy)` of the picture `transform` makes of a `w` by `h` one comes
/// from. `wl_output.transform` names: `_90` turns the picture a quarter counter-clockwise,
/// `Flipped` mirrors it left to right, `FlippedN` mirrors it, then turns it `N` degrees
/// counter-clockwise.
fn source_pixel(
    transform: Transform,
    (w, h): (usize, usize),
    (dx, dy): (usize, usize),
) -> (usize, usize) {
    match transform {
        Transform::_90 => (w - 1 - dy, dx),
        Transform::_180 => (w - 1 - dx, h - 1 - dy),
        Transform::_270 => (dy, h - 1 - dx),
        Transform::Flipped => (w - 1 - dx, dy),
        Transform::Flipped90 => (dy, dx),
        Transform::Flipped180 => (dx, h - 1 - dy),
        Transform::Flipped270 => (w - 1 - dy, h - 1 - dx),
        _ => (dx, dy),
    }
}

/// `rgba` (`width` by `height`) with `transform` applied; returns the new size and pixels.
pub fn apply(transform: Transform, width: u32, height: u32, rgba: &[u8]) -> (u32, u32, Vec<u8>) {
    let (w, h) = (width as usize, height as usize);
    let (dw, dh) = if swaps_axes(transform) {
        (h, w)
    } else {
        (w, h)
    };
    let mut out = vec![0; dw * dh * 4];
    for dy in 0..dh {
        for dx in 0..dw {
            let (sx, sy) = source_pixel(transform, (w, h), (dx, dy));
            let from = (sy * w + sx) * 4;
            let to = (dy * dw + dx) * 4;
            out[to..to + 4].copy_from_slice(&rgba[from..from + 4]);
        }
    }
    (dw as u32, dh as u32, out)
}

/// One pixel of `format`, as straight RGBA. The alpha of the shm formats is premultiplied.
fn to_rgba(format: Format, px: &[u8]) -> [u8; 4] {
    let unmultiply = |c: u8, a: u8| match a {
        0 | 255 => c,
        a => ((u16::from(c) * 255 + u16::from(a) / 2) / u16::from(a)).min(255) as u8,
    };
    match format {
        Format::Argb8888 => [
            unmultiply(px[2], px[3]),
            unmultiply(px[1], px[3]),
            unmultiply(px[0], px[3]),
            px[3],
        ],
        Format::Xrgb8888 => [px[2], px[1], px[0], 255],
        Format::Abgr8888 => [
            unmultiply(px[0], px[3]),
            unmultiply(px[1], px[3]),
            unmultiply(px[2], px[3]),
            px[3],
        ],
        Format::Xbgr8888 => [px[0], px[1], px[2], 255],
    }
}

impl Image {
    /// The picture of a frame: converted to RGBA, flipped when bottom-up, then turned by the
    /// frame's transform. `data` holds the frame in `format` with rows of `stride` bytes.
    pub fn from_frame(
        data: &[u8],
        stride: usize,
        format: Format,
        info: FrameInfo,
    ) -> io::Result<Image> {
        let (w, h) = (info.width as usize, info.height as usize);
        if w == 0 || h == 0 || stride < w * 4 || data.len() < stride * (h - 1) + w * 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the frame does not fit its buffer",
            ));
        }
        let mut rgba = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            let row = if info.y_invert { h - 1 - y } else { y };
            let line = &data[row * stride..row * stride + w * 4];
            for px in line.as_chunks::<4>().0 {
                rgba.extend_from_slice(&to_rgba(format, px));
            }
        }
        let (width, height, rgba) = if info.transform == Transform::Normal {
            (info.width, info.height, rgba)
        } else {
            apply(info.transform, info.width, info.height, &rgba)
        };
        Ok(Image {
            width,
            height,
            rgba,
        })
    }

    /// Drops the alpha: a monitor's picture is opaque whatever the compositor wrote there.
    pub fn make_opaque(&mut self) {
        for px in self.rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    /// The pixel at `(x, y)` as RGBA.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let at = (y as usize * self.width as usize + x as usize) * 4;
        self.rgba[at..at + 4].try_into().ok()
    }

    /// The rectangle `(x, y, width, height)`, which must lie inside the picture.
    pub fn crop(&self, (x, y, w, h): (u32, u32, u32, u32)) -> Image {
        Image {
            width: w,
            height: h,
            rgba: crop_rgba(&self.rgba, self.width, (x, y, w, h)),
        }
    }

    /// The picture at another size, by bilinear sampling.
    pub fn resized(&self, width: u32, height: u32) -> Image {
        if (width, height) == (self.width, self.height) {
            return self.clone();
        }
        let (sw, sh) = (self.width as usize, self.height as usize);
        let (dw, dh) = (width as usize, height as usize);
        let mut rgba = vec![0; dw * dh * 4];
        let sample = |x: usize, y: usize, c: usize| f32::from(self.rgba[(y * sw + x) * 4 + c]);
        for dy in 0..dh {
            // Pixel centres: the picture's edges stay its edges.
            let fy = ((dy as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
            let (y0, ty) = (fy.floor() as usize, fy.fract());
            let y1 = (y0 + 1).min(sh - 1);
            for dx in 0..dw {
                let fx =
                    ((dx as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
                let (x0, tx) = (fx.floor() as usize, fx.fract());
                let x1 = (x0 + 1).min(sw - 1);
                for c in 0..4 {
                    let top = sample(x0, y0, c) * (1.0 - tx) + sample(x1, y0, c) * tx;
                    let bottom = sample(x0, y1, c) * (1.0 - tx) + sample(x1, y1, c) * tx;
                    rgba[(dy * dw + dx) * 4 + c] =
                        (top * (1.0 - ty) + bottom * ty).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        Image {
            width,
            height,
            rgba,
        }
    }

    /// Writes the picture as a PNG at the given compression. The file is written beside `path` and renamed over it, so
    /// a failure leaves whatever was there.
    pub fn write_png(&self, path: &Path, compression: png::Compression) -> io::Result<()> {
        let partial = path.with_extension("png.part");
        let written = (|| {
            let mut encoder = png::Encoder::new(
                BufWriter::new(File::create(&partial)?),
                self.width,
                self.height,
            );
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(compression);
            let mut writer = encoder.write_header().map_err(io::Error::other)?;
            writer
                .write_image_data(&self.rgba)
                .map_err(io::Error::other)?;
            writer.finish().map_err(io::Error::other)?;
            std::fs::rename(&partial, path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        written
    }
}

/// The rows of an RGBA picture `width` pixels wide that fall in the rectangle.
pub fn crop_rgba(data: &[u8], width: u32, (x, y, w, h): (u32, u32, u32, u32)) -> Vec<u8> {
    let stride = width as usize * 4;
    let (x, w) = (x as usize * 4, w as usize * 4);
    let mut out = Vec::with_capacity(w * h as usize);
    for row in y as usize..(y + h) as usize {
        let start = row * stride + x;
        out.extend_from_slice(&data[start..start + w]);
    }
    out
}

// Capturing

/// One frame of `source` as a picture. Blocking.
pub fn grab(source: &Source, cursor: bool) -> io::Result<Image> {
    let mut session = Session::open(source, cursor)?;
    // The size can change between asking for it and the frame.
    for _ in 0..3 {
        let (width, height) = session.size();
        let stride = width as usize * 4;
        let mut data = vec![0; stride * height as usize];
        match session.next_frame(&mut data, stride) {
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {}
            Err(e) => return Err(e),
            Ok(info) => return Image::from_frame(&data, stride, session.format(), info),
        }
    }
    Err(io::Error::other("the size of the source keeps changing"))
}

/// The picture of one monitor.
pub struct OutputShot {
    pub output: Output,
    pub image: Image,
}

/// A picture of every monitor, in layout order. A monitor that cannot be captured is left
/// out with a warning; it is an error when none can. Blocking.
pub fn shoot_outputs(cursor: bool) -> io::Result<Vec<OutputShot>> {
    let mut shots = Vec::new();
    let mut failure = None;
    for output in outputs::list()? {
        match grab(&Source::Output(output.name.clone()), cursor) {
            Ok(mut image) => {
                image.make_opaque();
                shots.push(OutputShot { output, image });
            }
            Err(e) => {
                log::warn!("cannot capture {}: {e}", output.name);
                failure = Some(e);
            }
        }
    }
    match (shots.is_empty(), failure) {
        (true, Some(e)) => Err(e),
        (true, None) => Err(io::Error::other("the compositor has no outputs")),
        (false, _) => Ok(shots),
    }
}

// The desktop

/// Where a monitor's picture goes on the canvas, in canvas pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The canvas of a desktop of several monitors.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    /// Canvas pixels per logical pixel: the highest scale of any monitor.
    pub scale: f64,
    /// The place of each monitor, in the order given.
    pub places: Vec<Place>,
}

/// The canvas for `outputs` at the highest of their scales; `None` for no outputs.
pub fn layout(outputs: &[Output]) -> Option<Layout> {
    let (left, top, _, _) = outputs::bounds(outputs)?;
    let scale = outputs.iter().map(Output::scale).fold(1.0, f64::max);
    let px = |v: i32| (f64::from(v) * scale).round() as u32;
    let places: Vec<Place> = outputs
        .iter()
        .map(|o| Place {
            x: px(o.x - left),
            y: px(o.y - top),
            width: px(o.width).max(1),
            height: px(o.height).max(1),
        })
        .collect();
    Some(Layout {
        width: places.iter().map(|p| p.x + p.width).max()?,
        height: places.iter().map(|p| p.y + p.height).max()?,
        scale,
        places,
    })
}

/// The desktop as one picture: each monitor's picture at its place, scaled to the canvas'
/// resolution. What no monitor covers is transparent.
pub fn compose(shots: &[OutputShot]) -> Option<Image> {
    let outputs: Vec<Output> = shots.iter().map(|s| s.output.clone()).collect();
    let layout = layout(&outputs)?;
    let mut canvas = Image {
        width: layout.width,
        height: layout.height,
        rgba: vec![0; layout.width as usize * layout.height as usize * 4],
    };
    let row = layout.width as usize * 4;
    for (shot, place) in shots.iter().zip(&layout.places) {
        // Borrowed when the monitor already has the canvas' resolution: no extra frame copy.
        let fitted: std::borrow::Cow<'_, [u8]> =
            if (place.width, place.height) == (shot.image.width, shot.image.height) {
                std::borrow::Cow::Borrowed(&shot.image.rgba)
            } else {
                std::borrow::Cow::Owned(shot.image.resized(place.width, place.height).rgba)
            };
        let len = place.width as usize * 4;
        for y in 0..place.height as usize {
            let from = y * len;
            let to = (place.y as usize + y) * row + place.x as usize * 4;
            canvas.rgba[to..to + len].copy_from_slice(&fitted[from..from + len]);
        }
    }
    Some(canvas)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2 wide, 3 high; the pixels are numbered row by row, 0 to 5.
    fn numbered() -> Vec<u8> {
        (0..6u8).flat_map(|p| [p, 0, 0, 255]).collect()
    }

    fn reds(rgba: &[u8]) -> Vec<u8> {
        rgba.chunks(4).map(|p| p[0]).collect()
    }

    #[test]
    fn all_eight_transforms_of_a_small_picture() {
        // 0 1
        // 2 3
        // 4 5
        let cases = [
            (Transform::Normal, (2, 3), [0, 1, 2, 3, 4, 5]),
            (Transform::_90, (3, 2), [1, 3, 5, 0, 2, 4]),
            (Transform::_180, (2, 3), [5, 4, 3, 2, 1, 0]),
            (Transform::_270, (3, 2), [4, 2, 0, 5, 3, 1]),
            (Transform::Flipped, (2, 3), [1, 0, 3, 2, 5, 4]),
            (Transform::Flipped90, (3, 2), [0, 2, 4, 1, 3, 5]),
            (Transform::Flipped180, (2, 3), [4, 5, 2, 3, 0, 1]),
            (Transform::Flipped270, (3, 2), [5, 3, 1, 4, 2, 0]),
        ];
        for (transform, size, expected) in cases {
            let (w, h, out) = apply(transform, 2, 3, &numbered());
            assert_eq!((w, h), size, "{transform:?}");
            assert_eq!(reds(&out), expected, "{transform:?}");
        }
    }

    #[test]
    fn inverse_undoes_the_transform() {
        for transform in [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ] {
            let (w, h, turned) = apply(transform, 2, 3, &numbered());
            let (w, h, back) = apply(inverse(transform), w, h, &turned);
            assert_eq!((w, h), (2, 3), "{transform:?}");
            assert_eq!(back, numbered(), "{transform:?}");
        }
    }

    fn info(width: u32, height: u32, transform: Transform, y_invert: bool) -> FrameInfo {
        FrameInfo {
            width,
            height,
            transform,
            y_invert,
        }
    }

    #[test]
    fn shm_formats_become_rgba() {
        let pixel = [10, 20, 30, 255];
        let one = |format, info| Image::from_frame(&pixel, 4, format, info).unwrap().rgba;
        let still = info(1, 1, Transform::Normal, false);
        // Memory order B, G, R, A.
        assert_eq!(one(Format::Argb8888, still), [30, 20, 10, 255]);
        // R, G, B, A.
        assert_eq!(one(Format::Abgr8888, still), [10, 20, 30, 255]);
        // The X formats are opaque whatever the unused byte holds.
        let unused = [10, 20, 30, 7];
        let opaque = |format| Image::from_frame(&unused, 4, format, still).unwrap().rgba;
        assert_eq!(opaque(Format::Xrgb8888), [30, 20, 10, 255]);
        assert_eq!(opaque(Format::Xbgr8888), [10, 20, 30, 255]);
    }

    #[test]
    fn premultiplied_alpha_becomes_straight() {
        let half = [64, 32, 16, 128];
        let image = Image::from_frame(
            &half,
            4,
            Format::Argb8888,
            info(1, 1, Transform::Normal, false),
        )
        .unwrap();
        assert_eq!(image.rgba, [32, 64, 128, 128]);
        let clear = Image::from_frame(
            &[0, 0, 0, 0],
            4,
            Format::Argb8888,
            info(1, 1, Transform::Normal, false),
        )
        .unwrap();
        assert_eq!(clear.rgba, [0, 0, 0, 0]);
    }

    #[test]
    fn bottom_up_frames_are_flipped_before_the_transform() {
        // A 1x2 frame, bottom row first: red is the bottom pixel.
        let data = [0, 0, 255, 255, 0, 255, 0, 255];
        let upright = Image::from_frame(
            &data,
            4,
            Format::Xrgb8888,
            info(1, 2, Transform::Normal, true),
        )
        .unwrap();
        assert_eq!(upright.pixel(0, 0), Some([0, 255, 0, 255]));
        assert_eq!(upright.pixel(0, 1), Some([255, 0, 0, 255]));
        // Then turned: the bottom pixel moves to the right with a quarter turn clockwise.
        let turned = Image::from_frame(
            &data,
            4,
            Format::Xrgb8888,
            info(1, 2, Transform::_270, true),
        )
        .unwrap();
        assert_eq!((turned.width, turned.height), (2, 1));
        assert_eq!(turned.pixel(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(turned.pixel(1, 0), Some([0, 255, 0, 255]));
    }

    #[test]
    fn padded_rows_are_skipped() {
        // 1x2 with an 8-byte stride.
        let data = [1, 2, 3, 0, 9, 9, 9, 9, 4, 5, 6, 0];
        let image = Image::from_frame(
            &data,
            8,
            Format::Abgr8888,
            info(1, 2, Transform::Normal, false),
        )
        .unwrap();
        assert_eq!(image.rgba, [1, 2, 3, 0, 4, 5, 6, 0]);
        assert!(
            Image::from_frame(
                &data[..8],
                8,
                Format::Abgr8888,
                info(1, 2, Transform::Normal, false)
            )
            .is_err()
        );
    }

    fn output(name: &str, (x, y): (i32, i32), (w, h): (i32, i32), physical_width: i32) -> Output {
        Output {
            name: name.into(),
            description: String::new(),
            x,
            y,
            width: w,
            height: h,
            physical_width,
            physical_height: physical_width * h / w,
            integer_scale: 1,
            transform: Transform::Normal,
        }
    }

    #[test]
    fn mixed_scales_are_laid_out_at_the_highest_one() {
        // A 2x 1920x1080 output (3840 physical) left of a 1x one, the 1x one lower.
        let outputs = [
            output("a", (0, 0), (1920, 1080), 3840),
            output("b", (1920, 200), (1280, 720), 1280),
        ];
        let layout = layout(&outputs).unwrap();
        assert_eq!(layout.scale, 2.0);
        assert_eq!(
            layout.places,
            [
                Place {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160
                },
                Place {
                    x: 3840,
                    y: 400,
                    width: 2560,
                    height: 1440
                },
            ]
        );
        assert_eq!((layout.width, layout.height), (6400, 2160));
    }

    #[test]
    fn negative_positions_shift_the_canvas() {
        let outputs = [
            output("left", (-1280, -100), (1280, 720), 1280),
            output("main", (0, 0), (1920, 1080), 1920),
        ];
        let layout = layout(&outputs).unwrap();
        assert_eq!(layout.scale, 1.0);
        assert_eq!(
            layout.places,
            [
                Place {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720
                },
                Place {
                    x: 1280,
                    y: 100,
                    width: 1920,
                    height: 1080
                },
            ]
        );
        assert_eq!((layout.width, layout.height), (3200, 1180));
        assert_eq!(super::layout(&[]), None);
    }

    #[test]
    fn fractional_scale_wins_over_integer_ones() {
        // 1.5: 1280 logical, 1920 physical.
        let outputs = [
            output("a", (0, 0), (1280, 720), 1920),
            output("b", (1280, 0), (640, 360), 640),
        ];
        let layout = layout(&outputs).unwrap();
        assert_eq!(layout.scale, 1.5);
        assert_eq!(
            layout.places[1],
            Place {
                x: 1920,
                y: 0,
                width: 960,
                height: 540
            }
        );
    }

    fn solid(width: u32, height: u32, color: [u8; 4]) -> Image {
        Image {
            width,
            height,
            rgba: color.repeat((width * height) as usize),
        }
    }

    #[test]
    fn composite_puts_each_picture_at_its_place_and_scales_it() {
        let shots = [
            OutputShot {
                output: output("hi", (-2, 0), (2, 2), 4),
                image: solid(4, 4, [255, 0, 0, 255]),
            },
            OutputShot {
                output: output("lo", (0, 1), (2, 1), 2),
                image: solid(2, 1, [0, 0, 255, 255]),
            },
        ];
        let image = compose(&shots).unwrap();
        // Scale 2: 8 wide, 4 high; "hi" covers x 0..4, "lo" is doubled to x 4..8, y 2..4.
        assert_eq!((image.width, image.height), (8, 4));
        assert_eq!(image.pixel(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(image.pixel(3, 3), Some([255, 0, 0, 255]));
        assert_eq!(image.pixel(4, 2), Some([0, 0, 255, 255]));
        assert_eq!(image.pixel(7, 3), Some([0, 0, 255, 255]));
        // Nothing is there.
        assert_eq!(image.pixel(4, 0), Some([0, 0, 0, 0]));
        assert_eq!(image.pixel(8, 0), None);
    }

    #[test]
    fn resizing_keeps_a_flat_colour_and_the_corners() {
        let flat = solid(3, 3, [9, 8, 7, 255]).resized(7, 5);
        assert_eq!((flat.width, flat.height), (7, 5));
        assert!(flat.rgba.chunks(4).all(|p| p == [9, 8, 7, 255]));
        let two = Image {
            width: 2,
            height: 1,
            rgba: vec![0, 0, 0, 255, 200, 0, 0, 255],
        };
        let wide = two.resized(4, 1);
        assert_eq!(wide.pixel(0, 0), Some([0, 0, 0, 255]));
        assert_eq!(wide.pixel(3, 0), Some([200, 0, 0, 255]));
    }

    #[test]
    fn crop_keeps_the_rows_and_columns_inside() {
        let image = Image {
            width: 3,
            height: 2,
            rgba: (0..6u8).flat_map(|p| [p; 4]).collect(),
        };
        let cropped = image.crop((1, 0, 2, 2));
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(
            cropped.rgba,
            [1, 1, 1, 1, 2, 2, 2, 2, 4, 4, 4, 4, 5, 5, 5, 5]
        );
    }
}
