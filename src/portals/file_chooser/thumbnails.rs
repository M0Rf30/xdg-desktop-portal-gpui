//! Thumbnails for the file list: the freedesktop thumbnail cache (`$XDG_CACHE_HOME/thumbnails`)
//! read as file managers write it, PNG thumbnails made for the PNG files that have none, and
//! a bounded in-memory cache of what the list has asked for.
//!
//! A thumbnail lives at `<size>/<md5 of the file's URI>.png`, `size` being `normal` (128
//! pixels) or `large` (256), and tells which file it is of in its `Thumb::URI` and
//! `Thumb::MTime` text chunks: one whose modification time is not the file's is stale and
//! ignored. Only PNG files are made thumbnails of here, with the `png` crate and without
//! reading more of the image than one row at a time (an interlaced image has to be read
//! whole, so those are limited in size); other types show whatever another program cached.
//!
//! Everything blocking in this module is for a thread of its own; [`Cache`] belongs to the
//! dialog.

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Cursor, Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

use super::{paths, places};

/// The longest side, in pixels, of the thumbnails made here: the `normal` size.
pub const NORMAL: u32 = 128;
/// The longest side a cached thumbnail may have, whoever made it: `large` is 256.
const LARGEST: u32 = 256;
/// Bigger PNG files are not made thumbnails of: reading them would take too long.
const MAX_SOURCE_BYTES: u64 = 64 << 20;
/// Most pixels of an image that is read row by row.
const MAX_PIXELS: u64 = 100_000_000;
/// Most pixels of an interlaced image, which is held whole while it is read: 64 MB.
const MAX_INTERLACED_PIXELS: u64 = 16_000_000;
/// The `Software` text chunk of the thumbnails made here.
const SOFTWARE: &str = crate::APP_ID;

/// The folder the thumbnails are in.
pub fn cache_root() -> PathBuf {
    let home = places::home();
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".cache"))
        .join("thumbnails")
}

/// The thumbnail of the file at `path`, as a PNG, for it as it was at `mtime` (seconds):
/// the cached one, or else one made now when the file is a PNG (`mime` says so).
pub fn fetch(root: &Path, path: &Path, mtime: i64, mime: &str) -> Option<Vec<u8>> {
    let uri = paths::uri(path);
    lookup(root, &uri, mtime).or_else(|| {
        if mime == "image/png" && !path.starts_with(root) {
            generate(root, path, &uri, mtime)
        } else {
            None
        }
    })
}

/// The cached thumbnail of `uri` that is of the file as of `mtime`: `normal`, else `large`.
fn lookup(root: &Path, uri: &str, mtime: i64) -> Option<Vec<u8>> {
    let name = format!("{}.png", md5_hex(uri.as_bytes()));
    ["normal", "large"]
        .iter()
        .find_map(|size| read_valid(&root.join(size).join(&name), uri, mtime))
}

/// The PNG at `file` if it is a thumbnail of `uri` at `mtime` of a size worth keeping.
fn read_valid(file: &Path, uri: &str, mtime: i64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    // Thumbnails are small; a file that is not is not one.
    File::open(file)
        .ok()?
        .take(4 << 20)
        .read_to_end(&mut bytes)
        .ok()?;
    let reader = png::Decoder::new(Cursor::new(&bytes)).read_info().ok()?;
    let info = reader.info();
    if info.width.max(info.height) > LARGEST {
        return None;
    }
    let text = |key: &str| {
        info.uncompressed_latin1_text
            .iter()
            .find(|chunk| chunk.keyword == key)
            .map(|chunk| chunk.text.as_str())
    };
    let current = text("Thumb::URI")? == uri && text("Thumb::MTime")?.trim().parse() == Ok(mtime);
    current.then_some(bytes)
}

/// Makes the `normal` thumbnail of the PNG file `source` and stores it in the cache.
/// Returns the thumbnail even when it could not be stored.
fn generate(root: &Path, source: &Path, uri: &str, mtime: i64) -> Option<Vec<u8>> {
    let file = open_regular(source)?;
    let size = file.metadata().ok()?.len();
    let small = shrink(BufReader::new(file))?;
    let texts = [
        ("Software", SOFTWARE.to_owned()),
        ("Thumb::URI", uri.to_owned()),
        ("Thumb::MTime", mtime.to_string()),
        ("Thumb::Size", size.to_string()),
        ("Thumb::Image::Width", small.source_width.to_string()),
        ("Thumb::Image::Height", small.source_height.to_string()),
    ];
    let bytes = encode(&small, &texts)?;
    if let Err(e) = store(root, uri, &bytes) {
        log::debug!("cannot cache the thumbnail of {uri}: {e}");
    }
    Some(bytes)
}

/// Opens a regular file that is not too big to read. A named pipe is not opened for
/// reading: that would wait for a writer.
fn open_regular(path: &Path) -> Option<File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    (meta.is_file() && meta.len() <= MAX_SOURCE_BYTES).then_some(file)
}

/// Writes `bytes` as the `normal` thumbnail of `uri`: to a file of its own first, then
/// renamed into place, so nobody reads half of it. Folder and file are private to the user,
/// as the specification asks.
fn store(root: &Path, uri: &str, bytes: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = root.join("normal");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let name = md5_hex(uri.as_bytes());
    let temporary = dir.join(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| std::fs::rename(&temporary, dir.join(format!("{name}.png"))));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// An image reduced to fit [`NORMAL`], as straight (not premultiplied) 8-bit RGBA.
struct Small {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    source_width: u32,
    source_height: u32,
}

/// Reduces the PNG in `input` by averaging the pixels that fall into each pixel of the
/// result, weighted by their opacity. A row at a time, so a big image costs time and not
/// memory; interlaced images, which come in passes, are decoded whole.
fn shrink(input: impl BufRead + Seek) -> Option<Small> {
    let mut decoder = png::Decoder::new(input);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (width, height, interlaced) = {
        let info = reader.info();
        (info.width, info.height, info.interlaced)
    };
    let pixels = u64::from(width) * u64::from(height);
    let limit = if interlaced {
        MAX_INTERLACED_PIXELS
    } else {
        MAX_PIXELS
    };
    if pixels == 0 || pixels > limit {
        return None;
    }
    let (color, depth) = reader.output_color_type();
    let channels = match (color, depth) {
        (png::ColorType::Grayscale, png::BitDepth::Eight) => 1,
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => 2,
        (png::ColorType::Rgb, png::BitDepth::Eight) => 3,
        (png::ColorType::Rgba, png::BitDepth::Eight) => 4,
        _ => return None,
    };
    let scale = (f64::from(NORMAL) / f64::from(width.max(height))).min(1.0);
    let fit = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    let mut sum = Averager::new(fit(width), fit(height), width, height);
    if interlaced {
        let mut buffer = vec![0; reader.output_buffer_size()?];
        let frame = reader.next_frame(&mut buffer).ok()?;
        for (y, row) in buffer[..frame.buffer_size()]
            .chunks_exact(frame.line_size)
            .enumerate()
        {
            sum.add_row(y as u32, row, channels);
        }
    } else {
        for y in 0..height {
            let row = reader.next_row().ok()??;
            sum.add_row(y, row.data(), channels);
        }
    }
    Some(sum.finish())
}

/// The running sums of the source pixels that go into each pixel of a smaller image.
struct Averager {
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    /// The column of the result that each source column goes into.
    column: Vec<u32>,
    /// Per result pixel: opacity-weighted red, green and blue, opacity, and pixel count.
    cells: Vec<[u64; 5]>,
}

impl Averager {
    fn new(width: u32, height: u32, source_width: u32, source_height: u32) -> Self {
        let column = (0..source_width)
            .map(|x| (u64::from(x) * u64::from(width) / u64::from(source_width)) as u32)
            .collect();
        Self {
            width,
            height,
            source_width,
            source_height,
            column,
            cells: vec![[0; 5]; width as usize * height as usize],
        }
    }

    /// Adds source row `y`, `channels` samples per pixel.
    fn add_row(&mut self, y: u32, row: &[u8], channels: usize) {
        let target =
            (u64::from(y) * u64::from(self.height) / u64::from(self.source_height)) as usize;
        let cells = &mut self.cells[target * self.width as usize..][..self.width as usize];
        for (pixel, &x) in row.chunks_exact(channels).zip(&self.column) {
            let (rgb, alpha) = match *pixel {
                [gray] => ([gray; 3], 255),
                [gray, alpha] => ([gray; 3], alpha),
                [r, g, b] => ([r, g, b], 255),
                [r, g, b, alpha] => ([r, g, b], alpha),
                _ => continue,
            };
            let cell = &mut cells[x as usize];
            let alpha = u64::from(alpha);
            for (sum, sample) in cell.iter_mut().zip(rgb) {
                *sum += u64::from(sample) * alpha;
            }
            cell[3] += alpha;
            cell[4] += 1;
        }
    }

    fn finish(self) -> Small {
        let mut rgba = Vec::with_capacity(self.cells.len() * 4);
        for [r, g, b, alpha, count] in self.cells {
            if alpha == 0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let mean = |sum: u64| ((sum + alpha / 2) / alpha) as u8;
            rgba.extend_from_slice(&[
                mean(r),
                mean(g),
                mean(b),
                ((alpha + count / 2) / count.max(1)) as u8,
            ]);
        }
        Small {
            width: self.width,
            height: self.height,
            rgba,
            source_width: self.source_width,
            source_height: self.source_height,
        }
    }
}

/// `image` as a PNG with the text chunks `texts`.
fn encode(image: &Small, texts: &[(&str, String)]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    for (key, value) in texts {
        encoder
            .add_text_chunk((*key).to_owned(), value.clone())
            .ok()?;
    }
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&image.rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// The MD5 digest of `data` as 32 lower-case hex digits: the name the thumbnail cache gives
/// a file's thumbnail. Not for anything that needs a hash to be secure.
fn md5_hex(data: &[u8]) -> String {
    const SHIFT: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
    let constant: [u32; 64] =
        std::array::from_fn(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32);
    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for block in message.as_chunks::<64>().0 {
        let words: [u32; 16] = std::array::from_fn(|i| {
            u32::from_le_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ])
        });
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (mix, word) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let rotated = a
                .wrapping_add(mix)
                .wrapping_add(constant[i])
                .wrapping_add(words[word])
                .rotate_left(SHIFT[i / 16 * 4 + i % 4]);
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(rotated);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v);
        }
    }
    state
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What a thumbnail is looked up by: the file and the modification time it had.
pub type Key = (PathBuf, i64);

/// How many thumbnails are being fetched at once.
const MAX_LOADING: usize = 3;
/// How many keys without a thumbnail are remembered before they are forgotten.
const MAX_MISSING: usize = 2048;

enum Slot<V> {
    Loading,
    /// There is no thumbnail, and looking again would not change that.
    Missing,
    Ready {
        value: V,
        weight: usize,
        used: u64,
    },
}

/// What [`Cache::request`] found.
pub enum Request<V> {
    Ready(V),
    /// Not known yet: the caller must fetch it, and report with [`Cache::finish`].
    Fetch,
    /// Being fetched, or not to be had.
    Wait,
}

/// Thumbnails by file, the least recently shown dropped when they weigh more than a limit,
/// and at most [`MAX_LOADING`] being fetched at a time.
pub struct Cache<V> {
    slots: HashMap<Key, Slot<V>>,
    clock: u64,
    weight: usize,
    limit: usize,
    loading: usize,
}

impl<V: Clone> Cache<V> {
    /// A cache that keeps thumbnails weighing `limit` in all.
    pub fn new(limit: usize) -> Self {
        Self {
            slots: HashMap::new(),
            clock: 0,
            weight: 0,
            limit,
            loading: 0,
        }
    }

    /// The thumbnail for `key`; or [`Request::Fetch`], with the key now marked as loading,
    /// when it is not known and fetching is not already at its limit.
    pub fn request(&mut self, key: &Key) -> Request<V> {
        self.clock += 1;
        match self.slots.get_mut(key) {
            Some(Slot::Ready { value, used, .. }) => {
                *used = self.clock;
                Request::Ready(value.clone())
            }
            Some(_) => Request::Wait,
            None if self.loading < MAX_LOADING => {
                self.loading += 1;
                self.slots.insert(key.clone(), Slot::Loading);
                Request::Fetch
            }
            None => Request::Wait,
        }
    }

    /// Records the outcome of a fetch: the thumbnail and its weight, or nothing. Returns the
    /// thumbnails dropped to stay within the limit.
    pub fn finish(&mut self, key: Key, loaded: Option<(V, usize)>) -> Vec<V> {
        self.loading = self.loading.saturating_sub(1);
        let slot = match loaded {
            Some((value, weight)) => {
                self.weight += weight;
                self.clock += 1;
                Slot::Ready {
                    value,
                    weight,
                    used: self.clock,
                }
            }
            None => Slot::Missing,
        };
        self.slots.insert(key, slot);
        let mut dropped = Vec::new();
        while self.weight > self.limit {
            let oldest = self
                .slots
                .iter()
                .filter_map(|(key, slot)| match slot {
                    Slot::Ready { used, .. } => Some((*used, key)),
                    _ => None,
                })
                .min_by_key(|(used, _)| *used)
                .map(|(_, key)| key.clone());
            let Some(Slot::Ready { value, weight, .. }) =
                oldest.and_then(|key| self.slots.remove(&key))
            else {
                break;
            };
            self.weight -= weight;
            dropped.push(value);
        }
        if self.slots.len() > MAX_MISSING {
            self.slots.retain(|_, slot| !matches!(slot, Slot::Missing));
        }
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
        let image = Small {
            width,
            height,
            rgba: pixel.repeat((width * height) as usize),
            source_width: width,
            source_height: height,
        };
        encode(&image, &[]).unwrap()
    }

    fn temporary(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xdpg-thumbs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn decode(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        let mut buffer = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buffer).unwrap();
        buffer.truncate(frame.buffer_size());
        (frame.width, frame.height, buffer)
    }

    #[test]
    fn md5_matches_the_reference_digests() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
            ),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    #[test]
    fn a_made_thumbnail_is_cached_and_found_again_only_for_the_same_file_time() {
        let dir = temporary("make");
        let root = dir.join("cache");
        let source = dir.join("wide photo.png");
        std::fs::write(&source, solid(512, 256, [200, 100, 50, 255])).unwrap();

        let made = fetch(&root, &source, 1000, "image/png").expect("a thumbnail");
        let (width, height, pixels) = decode(&made);
        assert_eq!((width, height), (128, 64));
        assert_eq!(&pixels[..4], [200, 100, 50, 255]);

        // The cache now answers on its own, from where the specification puts it.
        let uri = paths::uri(&source);
        let file = root
            .join("normal")
            .join(format!("{}.png", md5_hex(uri.as_bytes())));
        assert!(file.is_file());
        assert_eq!(lookup(&root, &uri, 1000), Some(made));
        // A file changed since is not what the thumbnail shows; and a type that is not
        // a PNG is not made one.
        assert_eq!(lookup(&root, &uri, 1001), None);
        assert_eq!(fetch(&root, &source, 1001, "image/jpeg"), None);
        let mode = std::fs::metadata(&file).unwrap();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn thumbnails_of_other_programs_are_read_from_normal_or_large() {
        let dir = temporary("foreign");
        let uri = "file:///photos/a.jpg";
        let name = format!("{}.png", md5_hex(uri.as_bytes()));
        let texts = |uri: &str, mtime: &str| {
            [
                ("Thumb::URI", uri.to_owned()),
                ("Thumb::MTime", mtime.to_owned()),
            ]
        };
        let small = Small {
            width: 2,
            height: 2,
            rgba: vec![9; 16],
            source_width: 2,
            source_height: 2,
        };
        std::fs::create_dir_all(dir.join("large")).unwrap();
        let png = encode(&small, &texts(uri, "77")).unwrap();
        std::fs::write(dir.join("large").join(&name), &png).unwrap();
        assert_eq!(lookup(&dir, uri, 77), Some(png));
        assert_eq!(lookup(&dir, uri, 78), None);

        // A thumbnail that says it is of another file is not used.
        let other = encode(&small, &texts("file:///photos/b.jpg", "77")).unwrap();
        std::fs::create_dir_all(dir.join("normal")).unwrap();
        std::fs::write(dir.join("normal").join(&name), other).unwrap();
        assert_eq!(
            lookup(&dir, uri, 77).map(|p| p.len()),
            Some(decode_len(&dir, &name))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The size of the file in `large`, which stays the answer while `normal` is wrong.
    fn decode_len(dir: &Path, name: &str) -> usize {
        std::fs::metadata(dir.join("large").join(name))
            .unwrap()
            .len() as usize
    }

    #[test]
    fn shrinking_weights_pixels_by_opacity_and_keeps_small_images_their_size() {
        // Left half opaque red, right half invisible green: the average is red.
        let mut rgba = Vec::new();
        for _ in 0..4 {
            rgba.extend_from_slice(&[255, 0, 0, 255, 0, 255, 0, 0]);
        }
        let image = Small {
            width: 8,
            height: 1,
            rgba: rgba.clone(),
            source_width: 8,
            source_height: 1,
        };
        let mut sum = Averager::new(1, 1, 8, 1);
        sum.add_row(0, &image.rgba, 4);
        assert_eq!(sum.finish().rgba, [255, 0, 0, 128]);

        let small = shrink(Cursor::new(encode(&image, &[]).unwrap())).unwrap();
        assert_eq!((small.width, small.height), (8, 1));
        // Nothing is averaged, and an invisible pixel has no colour left to keep.
        let expected: Vec<u8> = [255, 0, 0, 255, 0, 0, 0, 0].repeat(4);
        assert_eq!(small.rgba, expected);
    }

    #[test]
    fn cache_drops_the_least_recently_shown_and_limits_fetches() {
        let mut cache: Cache<&str> = Cache::new(10);
        let key = |n: i64| (PathBuf::from("/f"), n);
        assert!(matches!(cache.request(&key(1)), Request::Fetch));
        assert!(matches!(cache.request(&key(1)), Request::Wait));
        assert!(matches!(cache.request(&key(2)), Request::Fetch));
        assert!(matches!(cache.request(&key(3)), Request::Fetch));
        // Three are being fetched: no more until one is done.
        assert!(matches!(cache.request(&key(4)), Request::Wait));
        assert!(cache.finish(key(1), Some(("one", 4))).is_empty());
        assert!(cache.finish(key(2), Some(("two", 4))).is_empty());
        assert!(cache.finish(key(3), None).is_empty());
        assert!(matches!(cache.request(&key(3)), Request::Wait));
        // `one` is shown again, so `two` is the one to go when a third does not fit.
        assert!(matches!(cache.request(&key(1)), Request::Ready("one")));
        assert!(matches!(cache.request(&key(4)), Request::Fetch));
        assert_eq!(cache.finish(key(4), Some(("four", 4))), ["two"]);
        assert!(matches!(cache.request(&key(2)), Request::Fetch));
    }
}
