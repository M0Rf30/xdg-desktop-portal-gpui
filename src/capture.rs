//! Frames of a monitor or a window, through the Wayland capture protocols:
//! `ext-image-copy-capture-v1` (with `ext-output-image-capture-source-manager-v1` and
//! `ext-foreign-toplevel-image-capture-source-manager-v1`), else `zwlr_screencopy_manager_v1`
//! for monitors.
//!
//! A [`Session`] owns a Wayland connection of its own (so it never touches GPUI and can live
//! on any thread) and a single shared-memory buffer reused for every frame. Its API is
//! blocking: [`Session::next_frame`] waits for the compositor. The two protocols differ in how
//! they describe a frame, and the differences are settled here:
//!
//! * `ext-image-copy-capture` announces the buffer constraints (size, shm formats) on the
//!   session and re-announces them when they change; the transform comes with each frame.
//! * `wlr-screencopy` announces them per frame, and says nothing about the transform: the
//!   buffer is in the output's own orientation, so `wl_output.transform` is used.
//!
//! [`FrameInfo::transform`] is the transform to apply to the buffer to get the picture as the
//! user sees it, in `wl_output.transform`'s own terms (see [`image::apply`]); both protocols
//! tell the transform the compositor applied *to* the picture, so what is reported is its
//! inverse.
//!
//! On top of the frames sit the pictures the screenshot portal needs, see [`image`]: one
//! normalized RGBA image per frame and a composite of every output at its place in the
//! desktop.

mod ext;
pub mod image;
mod wlr;

use std::{
    fs::File,
    io,
    os::{
        fd::AsFd,
        unix::{fs::FileExt, net::UnixStream},
    },
};

use nix::sys::memfd::{MFdFlags, memfd_create};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::{self, Transform, WlOutput},
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
};
use wayland_protocols::{
    ext::foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
    },
    xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::ZxdgOutputManagerV1,
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};

pub use self::image::{Image, OutputShot, compose, crop_rgba, shoot_outputs};

/// Pixel layouts of the shm buffers this module hands out (`wl_shm` formats: the names
/// read as a little-endian 32-bit word, so `Argb8888` is B, G, R, A in memory).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Argb8888,
    Xrgb8888,
    Abgr8888,
    Xbgr8888,
}

impl Format {
    /// In the order a format is picked when the compositor offers several.
    const PREFERRED: [Format; 4] = [
        Format::Argb8888,
        Format::Xrgb8888,
        Format::Abgr8888,
        Format::Xbgr8888,
    ];

    fn from_wl(format: wl_shm::Format) -> Option<Self> {
        match format {
            wl_shm::Format::Argb8888 => Some(Format::Argb8888),
            wl_shm::Format::Xrgb8888 => Some(Format::Xrgb8888),
            wl_shm::Format::Abgr8888 => Some(Format::Abgr8888),
            wl_shm::Format::Xbgr8888 => Some(Format::Xbgr8888),
            _ => None,
        }
    }

    fn to_wl(self) -> wl_shm::Format {
        match self {
            Format::Argb8888 => wl_shm::Format::Argb8888,
            Format::Xrgb8888 => wl_shm::Format::Xrgb8888,
            Format::Abgr8888 => wl_shm::Format::Abgr8888,
            Format::Xbgr8888 => wl_shm::Format::Xbgr8888,
        }
    }

    /// The format to use out of what a compositor offers; `None` when it offers none of ours.
    fn choose(offered: &[Format]) -> Option<Format> {
        Self::PREFERRED.into_iter().find(|f| offered.contains(f))
    }
}

/// What one captured frame looks like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    /// The transform to apply to the buffer to get the picture as the user sees it.
    pub transform: Transform,
    /// The rows are bottom-up.
    pub y_invert: bool,
}

/// What to capture.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// A monitor, by connector (`outputs::Output::name`).
    Output(String),
    /// A window, by `ext_foreign_toplevel_handle_v1.identifier`.
    Toplevel(String),
}

/// A window the compositor lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toplevel {
    pub identifier: String,
    pub app_id: String,
    pub title: String,
}

/// Which kinds of source the compositor can capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Support {
    pub outputs: bool,
    pub toplevels: bool,
}

/// What a set of advertised globals allows. Windows need the `ext` protocols; monitors
/// can fall back to wlr-screencopy.
pub fn support_of(interfaces: &[String]) -> Support {
    let has = |name: &str| interfaces.iter().any(|i| i == name);
    let ext = has("wl_shm") && has("ext_image_copy_capture_manager_v1");
    Support {
        outputs: has("wl_shm")
            && ((ext && has("ext_output_image_capture_source_manager_v1"))
                || has("zwlr_screencopy_manager_v1")),
        toplevels: ext
            && has("ext_foreign_toplevel_image_capture_source_manager_v1")
            && has("ext_foreign_toplevel_list_v1"),
    }
}

/// The interface names of every global the compositor advertises. Blocking.
pub fn interfaces() -> io::Result<Vec<String>> {
    let connection = Connection::connect_to_env().map_err(io::Error::other)?;
    let (globals, _queue) = registry_queue_init::<State>(&connection).map_err(io::Error::other)?;
    Ok(globals
        .contents()
        .clone_list()
        .into_iter()
        .map(|global| global.interface)
        .collect())
}

/// What the compositor can capture, from its globals. Blocking; nothing without a
/// compositor to ask.
pub fn support() -> Support {
    interfaces().map_or_else(|_| Support::default(), |i| support_of(&i))
}

/// The windows the compositor lists, from `ext-foreign-toplevel-list-v1`. Blocking. Empty
/// when the compositor does not have the protocol.
pub fn toplevels() -> io::Result<Vec<Toplevel>> {
    let mut link = Link::connect()?;
    let Some(list) = link.bind_toplevel_list() else {
        return Ok(Vec::new());
    };
    link.roundtrip()?;
    // The properties of the handles come after the handles.
    link.roundtrip()?;
    let toplevels = link
        .state
        .handles
        .iter()
        .filter(|h| !h.identifier.is_empty() && !h.closed)
        .map(|h| Toplevel {
            identifier: h.identifier.clone(),
            app_id: h.app_id.clone(),
            title: h.title.clone(),
        })
        .collect();
    list.stop();
    Ok(toplevels)
}

// The connection

/// One of the compositor's monitors, as this connection sees it.
struct OutputEntry {
    proxy: WlOutput,
    /// The registry name, to notice the monitor being unplugged.
    global: u32,
    name: Option<String>,
    transform: Transform,
    removed: bool,
}

/// One entry of `ext-foreign-toplevel-list-v1`.
struct Handle {
    proxy: ExtForeignToplevelHandleV1,
    identifier: String,
    app_id: String,
    title: String,
    closed: bool,
}

/// What the events of the connection said so far.
#[derive(Default)]
struct State {
    outputs: Vec<OutputEntry>,
    handles: Vec<Handle>,
    /// The toplevel list sent `finished`, so it may be destroyed.
    list_finished: bool,
    ext: ext::State,
    wlr: wlr::State,
}

impl State {
    /// The monitor called `name` (a connector).
    fn output(&self, name: &str) -> Option<usize> {
        self.outputs
            .iter()
            .position(|o| !o.removed && o.name.as_deref() == Some(name))
    }
}

/// A connection with its queue, the globals and what the events said.
struct Link {
    connection: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    globals: GlobalList,
    state: State,
}

impl Link {
    fn connect() -> io::Result<Self> {
        let connection = Connection::connect_to_env().map_err(io::Error::other)?;
        let (globals, queue) =
            registry_queue_init::<State>(&connection).map_err(io::Error::other)?;
        let qh = queue.handle();
        Ok(Self {
            connection,
            queue,
            qh,
            globals,
            state: State::default(),
        })
    }

    fn roundtrip(&mut self) -> io::Result<()> {
        self.queue
            .roundtrip(&mut self.state)
            .map(|_| ())
            .map_err(dispatch_error)
    }

    /// Dispatches events until `done` holds for the state.
    fn wait(&mut self, mut done: impl FnMut(&State) -> bool) -> io::Result<()> {
        while !done(&self.state) {
            self.queue
                .blocking_dispatch(&mut self.state)
                .map_err(dispatch_error)?;
        }
        Ok(())
    }

    /// Dispatches what has already arrived, without waiting for more.
    fn refresh(&mut self) -> io::Result<()> {
        if let Some(guard) = self.queue.prepare_read() {
            // `WouldBlock` is "nothing new"; a dead connection shows on the dispatch.
            let _ = guard.read();
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map(|_| ())
            .map_err(dispatch_error)
    }

    /// Binds every `wl_output` and learns their connectors. Run once, before the monitors
    /// are looked up by name.
    fn bind_outputs(&mut self) -> io::Result<()> {
        for global in self.globals.contents().clone_list() {
            if global.interface == WlOutput::interface().name {
                let index = self.state.outputs.len();
                let proxy: WlOutput = self.globals.registry().bind(
                    global.name,
                    global.version.min(4),
                    &self.qh,
                    index,
                );
                self.state.outputs.push(OutputEntry {
                    proxy,
                    global: global.name,
                    name: None,
                    transform: Transform::Normal,
                    removed: false,
                });
            }
        }
        self.roundtrip()?;
        // wl_output before version 4 has no name; xdg-output has one.
        if self.state.outputs.iter().any(|o| o.name.is_none())
            && let Ok(manager) = self
                .globals
                .bind::<ZxdgOutputManagerV1, _, _>(&self.qh, 2..=3, ())
        {
            for (index, output) in self.state.outputs.iter().enumerate() {
                if output.name.is_none() {
                    manager.get_xdg_output(&output.proxy, &self.qh, index);
                }
            }
            self.roundtrip()?;
            manager.destroy();
        }
        Ok(())
    }

    /// Binds `ext_foreign_toplevel_list_v1`; `None` without it.
    fn bind_toplevel_list(&mut self) -> Option<ExtForeignToplevelListV1> {
        self.globals
            .bind::<ExtForeignToplevelListV1, _, _>(&self.qh, 1..=1, ())
            .ok()
    }

    /// Ends the listing on a connection that lives on: every handle left alive keeps getting
    /// title events, which a paused capture does not read, and the compositor drops a client
    /// whose socket stays full.
    fn close_toplevel_list(&mut self, list: &ExtForeignToplevelListV1) -> io::Result<()> {
        list.stop();
        // `finished` answers `stop`; until it came, windows may still be announced.
        self.roundtrip()?;
        for handle in self.state.handles.drain(..) {
            handle.proxy.destroy();
        }
        if self.state.list_finished {
            list.destroy();
        }
        Ok(())
    }

    fn shm(&self) -> io::Result<WlShm> {
        self.globals
            .bind::<WlShm, _, _>(&self.qh, 1..=1, ())
            .map_err(|e| io::Error::new(io::ErrorKind::Unsupported, format!("no wl_shm: {e}")))
    }
}

/// A dead connection is a gone source: the compositor stopped or went away.
fn dispatch_error(error: wayland_client::DispatchError) -> io::Error {
    match error {
        wayland_client::DispatchError::Backend(wayland_client::backend::WaylandError::Io(e)) => {
            io::Error::new(io::ErrorKind::BrokenPipe, e)
        }
        other => io::Error::other(other),
    }
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, what.to_string())
}

// The shm buffer

/// The `wl_buffer` frames are copied into, with the memfd behind it. The picture is read back
/// with `pread`, which is one copy like a mapping would be and needs no `unsafe`.
struct ShmBuffer {
    file: File,
    buffer: WlBuffer,
    width: u32,
    height: u32,
    stride: u32,
    format: Format,
}

impl ShmBuffer {
    fn new(
        shm: &WlShm,
        qh: &QueueHandle<State>,
        (width, height): (u32, u32),
        stride: u32,
        format: Format,
    ) -> io::Result<Self> {
        let length = u64::from(stride) * u64::from(height);
        let size = i32::try_from(length).map_err(|_| io::Error::other("the frame is too big"))?;
        let file = File::from(memfd_create(c"xdpg-capture", MFdFlags::MFD_CLOEXEC)?);
        file.set_len(length)?;
        let pool = shm.create_pool(file.as_fd(), size, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format.to_wl(),
            qh,
            (),
        );
        pool.destroy();
        Ok(Self {
            file,
            buffer,
            width,
            height,
            stride,
            format,
        })
    }

    fn matches(&self, size: (u32, u32), stride: u32, format: Format) -> bool {
        (self.width, self.height) == size && self.stride == stride && self.format == format
    }

    /// Copies the pixels into `dst`, rows of `dst_stride` bytes.
    fn read_into(&self, dst: &mut [u8], dst_stride: usize) -> io::Result<()> {
        let row = self.width as usize * 4;
        let (height, stride) = (self.height as usize, self.stride as usize);
        if dst_stride == stride && dst.len() >= stride * height {
            return self.file.read_exact_at(&mut dst[..stride * height], 0);
        }
        for y in 0..height {
            let start = y * dst_stride;
            self.file
                .read_exact_at(&mut dst[start..start + row], (y * stride) as u64)?;
        }
        Ok(())
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

/// Whether a destination of `len` bytes with rows of `stride` bytes holds a `width` by
/// `height` frame of 4-byte pixels.
fn fits(len: usize, stride: usize, (width, height): (u32, u32)) -> bool {
    let row = width as usize * 4;
    stride >= row && height > 0 && len >= stride * (height as usize - 1) + row
}

// The session

enum Backend {
    Ext(ext::Capture),
    Wlr(wlr::Capture),
}

/// A running capture of one monitor or window. Frames are taken one at a time with
/// [`Session::next_frame`].
pub struct Session {
    link: Link,
    shm: WlShm,
    buffer: Option<ShmBuffer>,
    backend: Backend,
    size: (u32, u32),
    format: Format,
}

/// Makes the [`Session`] it came from fail its pending and future frames with `BrokenPipe`,
/// from any thread: a blocked [`Session::next_frame`] has no other way to be woken, since a
/// still picture produces no frames.
pub struct Interrupt(UnixStream);

impl Interrupt {
    pub fn fire(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

impl Session {
    /// Starts capturing `source`; `cursor` paints the pointer into the frames.
    ///
    /// `ext-image-copy-capture` is used when the compositor has it, else wlr-screencopy for
    /// outputs; windows need the former. Blocking.
    pub fn open(source: &Source, cursor: bool) -> io::Result<Session> {
        let mut link = Link::connect()?;
        let shm = link.shm()?;
        let (backend, size, format) = if ext::Capture::available(&link, source) {
            let (capture, size, format) = ext::Capture::open(&mut link, source, cursor)?;
            (Backend::Ext(capture), size, format)
        } else if let Source::Output(name) = source
            && wlr::Capture::available(&link)
        {
            let (capture, size, format) = wlr::Capture::open(&mut link, name, cursor)?;
            (Backend::Wlr(capture), size, format)
        } else {
            return Err(unsupported("the compositor cannot capture this source"));
        };
        Ok(Session {
            link,
            shm,
            buffer: None,
            backend,
            size,
            format,
        })
    }

    /// The size of the next frame in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// A handle to wake [`Session::next_frame`] from another thread, see [`Interrupt`].
    pub fn interrupt(&self) -> io::Result<Interrupt> {
        let fd = self
            .link
            .connection
            .backend()
            .poll_fd()
            .try_clone_to_owned()?;
        Ok(Interrupt(UnixStream::from(fd)))
    }

    /// Blocks until the compositor delivers the next frame (after the first one: only when
    /// there is new damage), copies it into `dst` (rows of `stride` bytes, [`Session::format`]
    /// layout) and describes it.
    ///
    /// Fails with `InvalidInput` when `dst` is too small for the current size, which can have
    /// changed since the last frame: read [`Session::size`] again. `BrokenPipe` means the
    /// source is gone: the window closed, the output was unplugged, or the compositor stopped
    /// the session.
    pub fn next_frame(&mut self, dst: &mut [u8], stride: usize) -> io::Result<FrameInfo> {
        let info = match &mut self.backend {
            Backend::Ext(capture) => capture.frame(
                &mut self.link,
                &self.shm,
                &mut self.buffer,
                &mut self.size,
                &mut self.format,
                (dst.len(), stride),
            )?,
            Backend::Wlr(capture) => capture.frame(
                &mut self.link,
                &self.shm,
                &mut self.buffer,
                &mut self.size,
                &mut self.format,
                (dst.len(), stride),
            )?,
        };
        let buffer = self.buffer.as_ref().expect("a frame was captured into it");
        buffer.read_into(dst, stride)?;
        Ok(info)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        match &self.backend {
            Backend::Ext(capture) => capture.destroy(),
            Backend::Wlr(capture) => capture.destroy(),
        }
        self.buffer = None;
        let _ = self.link.connection.flush();
    }
}

/// Makes the buffer for frames of `size` (with `stride`) in `format` unless the one at hand
/// fits already.
fn ensure_buffer(
    link: &Link,
    shm: &WlShm,
    buffer: &mut Option<ShmBuffer>,
    size: (u32, u32),
    stride: u32,
    format: Format,
) -> io::Result<()> {
    if buffer
        .as_ref()
        .is_none_or(|b| !b.matches(size, stride, format))
    {
        *buffer = Some(ShmBuffer::new(shm, &link.qh, size, stride, format)?);
    }
    Ok(())
}

// Events common to both protocols

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore ZxdgOutputManagerV1);

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            for output in state.outputs.iter_mut().filter(|o| o.global == name) {
                output.removed = true;
            }
        }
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
        let Some(output) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => output.transform = transform,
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
        if let (zxdg_output_v1::Event::Name { name }, Some(output)) =
            (event, state.outputs.get_mut(*index))
        {
            output.name.get_or_insert(name);
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                state.handles.push(Handle {
                    proxy: toplevel,
                    identifier: String::new(),
                    app_id: String::new(),
                    title: String::new(),
                    closed: false,
                });
            }
            ext_foreign_toplevel_list_v1::Event::Finished => state.list_finished = true,
            _ => {}
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(handle) = state
            .handles
            .iter_mut()
            .find(|h| h.proxy.id() == proxy.id())
        else {
            return;
        };
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                handle.identifier = identifier;
            }
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => handle.app_id = app_id,
            ext_foreign_toplevel_handle_v1::Event::Title { title } => handle.title = title,
            ext_foreign_toplevel_handle_v1::Event::Closed => handle.closed = true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn format_preference_is_argb_first() {
        assert_eq!(
            Format::choose(&[Format::Xbgr8888, Format::Xrgb8888]),
            Some(Format::Xrgb8888)
        );
        assert_eq!(
            Format::choose(&[Format::Xrgb8888, Format::Argb8888]),
            Some(Format::Argb8888)
        );
        assert_eq!(Format::choose(&[]), None);
    }

    #[test]
    fn wl_formats_round_trip() {
        for format in Format::PREFERRED {
            assert_eq!(Format::from_wl(format.to_wl()), Some(format));
        }
        assert_eq!(Format::from_wl(wl_shm::Format::Rgb565), None);
    }

    #[test]
    fn support_follows_the_globals() {
        assert_eq!(support_of(&[]), Support::default());
        let wlr = names(&["wl_shm", "zwlr_screencopy_manager_v1"]);
        assert_eq!(
            support_of(&wlr),
            Support {
                outputs: true,
                toplevels: false
            }
        );
        let ext_outputs = names(&[
            "wl_shm",
            "ext_image_copy_capture_manager_v1",
            "ext_output_image_capture_source_manager_v1",
        ]);
        assert_eq!(
            support_of(&ext_outputs),
            Support {
                outputs: true,
                toplevels: false
            }
        );
        let all = names(&[
            "wl_shm",
            "ext_image_copy_capture_manager_v1",
            "ext_output_image_capture_source_manager_v1",
            "ext_foreign_toplevel_image_capture_source_manager_v1",
            "ext_foreign_toplevel_list_v1",
        ]);
        assert_eq!(
            support_of(&all),
            Support {
                outputs: true,
                toplevels: true
            }
        );
        // The source managers alone do not copy anything.
        assert_eq!(
            support_of(&names(&[
                "wl_shm",
                "ext_output_image_capture_source_manager_v1"
            ])),
            Support::default()
        );
        // Without shm there is nowhere to copy to.
        assert_eq!(
            support_of(&names(&["zwlr_screencopy_manager_v1"])),
            Support::default()
        );
    }

    #[test]
    fn destination_must_hold_every_row() {
        // 4x2 pixels: 16-byte rows.
        assert!(fits(32, 16, (4, 2)));
        // Padded rows: the last one needs no padding.
        assert!(fits(16 + 20, 20, (4, 2)));
        assert!(!fits(31, 16, (4, 2)));
        // A stride shorter than a row.
        assert!(!fits(64, 8, (4, 2)));
        assert!(!fits(64, 16, (4, 0)));
    }
}
