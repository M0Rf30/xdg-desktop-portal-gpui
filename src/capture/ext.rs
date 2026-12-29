//! Capturing through `ext-image-copy-capture-v1`: the buffer constraints belong to the
//! session and are re-announced when they change, frames are requested one at a time.

use std::io;

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_output::Transform, wl_shm::WlShm},
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
        ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
    },
};

use super::{
    Format, FrameInfo, Link, ShmBuffer, Source, State as Shared, ensure_buffer, fits,
    image::inverse, unsupported,
};

/// How often a failed frame is tried again before the source counts as lost. A frame refused
/// because the constraints changed under it does not count.
const RETRIES: u32 = 3;

/// What the session said about the buffers it takes.
#[derive(Clone)]
struct Constraints {
    size: (u32, u32),
    formats: Vec<Format>,
}

/// Why a frame failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unknown,
    Constraints,
    Stopped,
}

/// The events of the frame in flight.
#[derive(Default)]
struct FrameState {
    transform: Option<Transform>,
    outcome: Option<Result<(), Failure>>,
}

#[derive(Default)]
pub struct State {
    /// The constraint events since the last `done`.
    pending_size: Option<(u32, u32)>,
    pending_formats: Vec<Format>,
    /// The last complete set.
    constraints: Option<Constraints>,
    stopped: bool,
    frame: FrameState,
}

pub struct Capture {
    session: ExtImageCopyCaptureSessionV1,
}

impl Capture {
    /// Whether the compositor can serve `source` through this protocol.
    pub fn available(link: &Link, source: &Source) -> bool {
        let has = |name: &str| {
            link.globals
                .contents()
                .with_list(|list| list.iter().any(|g| g.interface == name))
        };
        has(ExtImageCopyCaptureManagerV1::interface().name)
            && match source {
                Source::Output(_) => has(ExtOutputImageCaptureSourceManagerV1::interface().name),
                Source::Toplevel(_) => {
                    has(ExtForeignToplevelImageCaptureSourceManagerV1::interface().name)
                        && has(ExtForeignToplevelListV1::interface().name)
                }
            }
    }

    /// Starts the session and waits for its first constraints; returns the frame size and
    /// the format that will be used.
    pub fn open(
        link: &mut Link,
        source: &Source,
        cursor: bool,
    ) -> io::Result<(Self, (u32, u32), Format)> {
        let manager: ExtImageCopyCaptureManagerV1 = link
            .globals
            .bind(&link.qh, 1..=1, ())
            .map_err(io::Error::other)?;
        let source = create_source(link, source)?;
        let options = if cursor {
            Options::PaintCursors
        } else {
            Options::empty()
        };
        let session = manager.create_session(&source, options, &link.qh, ());
        source.destroy();
        manager.destroy();
        let capture = Capture { session };
        link.wait(|s| s.ext.constraints.is_some() || s.ext.stopped)?;
        if link.state.ext.stopped {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let (size, format) = capture.constraints(link)?;
        Ok((capture, size, format))
    }

    fn constraints(&self, link: &Link) -> io::Result<((u32, u32), Format)> {
        let constraints = link
            .state
            .ext
            .constraints
            .as_ref()
            .ok_or_else(|| io::Error::other("the compositor sent no buffer constraints"))?;
        let format = Format::choose(&constraints.formats)
            .ok_or_else(|| unsupported("the compositor offers no shm format we handle"))?;
        Ok((constraints.size, format))
    }

    /// Takes the next frame into `buffer` (made to fit the constraints) and describes it.
    /// `dst` is the length and stride of the caller's destination, checked before asking.
    pub fn frame(
        &mut self,
        link: &mut Link,
        shm: &WlShm,
        buffer: &mut Option<ShmBuffer>,
        size: &mut (u32, u32),
        format: &mut Format,
        (len, stride): (usize, usize),
    ) -> io::Result<FrameInfo> {
        let mut failures = 0;
        // The size and format of a frame just refused for its buffer.
        let mut refused = None;
        loop {
            link.refresh()?;
            if link.state.ext.stopped {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            (*size, *format) = self.constraints(link)?;
            // A window being resized is refused frame after frame, each time with new
            // constraints; only a refusal that changes nothing is the source failing.
            if refused.take() == Some((*size, *format)) {
                count_failure(&mut failures)?;
            }
            if !fits(len, stride, *size) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the destination is smaller than the frame",
                ));
            }
            ensure_buffer(link, shm, buffer, *size, size.0 * 4, *format)?;
            let Some(shm_buffer) = buffer.as_ref() else {
                return Err(io::Error::other("no buffer"));
            };
            link.state.ext.frame = FrameState::default();
            let frame = self.session.create_frame(&link.qh, ());
            frame.attach_buffer(&shm_buffer.buffer);
            frame.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
            frame.capture();
            let waited = link.wait(|s| s.ext.frame.outcome.is_some() || s.ext.stopped);
            frame.destroy();
            waited?;
            match link.state.ext.frame.outcome.take() {
                Some(Ok(())) => {
                    let transform = link.state.ext.frame.transform.unwrap_or(Transform::Normal);
                    return Ok(FrameInfo {
                        width: size.0,
                        height: size.1,
                        transform: inverse(transform),
                        y_invert: false,
                    });
                }
                Some(Err(Failure::Stopped)) | None => {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Some(Err(Failure::Constraints)) => {
                    // Whatever the compositor announces next is in before it is compared.
                    link.roundtrip()?;
                    refused = Some((*size, *format));
                }
                Some(Err(Failure::Unknown)) => count_failure(&mut failures)?,
            }
        }
    }

    pub fn destroy(&self) {
        self.session.destroy();
    }
}

/// Counts one more failed frame; an error once there were too many.
fn count_failure(failures: &mut u32) -> io::Result<()> {
    *failures += 1;
    if *failures > RETRIES {
        return Err(io::Error::other("the compositor keeps failing the frame"));
    }
    Ok(())
}

/// The `ext_image_capture_source_v1` for `source`.
fn create_source(link: &mut Link, source: &Source) -> io::Result<ExtImageCaptureSourceV1> {
    match source {
        Source::Output(name) => {
            link.bind_outputs()?;
            let index = link.state.output(name).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("no output called {name}"))
            })?;
            let manager: ExtOutputImageCaptureSourceManagerV1 = link
                .globals
                .bind(&link.qh, 1..=1, ())
                .map_err(io::Error::other)?;
            let created = manager.create_source(&link.state.outputs[index].proxy, &link.qh, ());
            manager.destroy();
            Ok(created)
        }
        Source::Toplevel(identifier) => {
            let list = link
                .bind_toplevel_list()
                .ok_or_else(|| unsupported("the compositor lists no windows"))?;
            link.roundtrip()?;
            // The identifiers come with the handles' first events.
            link.roundtrip()?;
            let handle = link
                .state
                .handles
                .iter()
                .find(|h| &h.identifier == identifier && !h.closed)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "the window is gone".to_string())
                })?;
            let manager: ExtForeignToplevelImageCaptureSourceManagerV1 = link
                .globals
                .bind(&link.qh, 1..=1, ())
                .map_err(io::Error::other)?;
            let created = manager.create_source(&handle.proxy, &link.qh, ());
            manager.destroy();
            link.close_toplevel_list(&list)?;
            Ok(created)
        }
    }
}

delegate_noop!(Shared: ignore ExtImageCopyCaptureManagerV1);
delegate_noop!(Shared: ignore ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(Shared: ignore ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(Shared: ignore ExtImageCaptureSourceV1);

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for Shared {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let ext = &mut state.ext;
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                ext.pending_size = Some((width, height));
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: WEnum::Value(format),
            } => {
                ext.pending_formats.extend(Format::from_wl(format));
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                if let Some(size) = ext.pending_size.take() {
                    ext.constraints = Some(Constraints {
                        size,
                        formats: std::mem::take(&mut ext.pending_formats),
                    });
                }
            }
            ext_image_copy_capture_session_v1::Event::Stopped => ext.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for Shared {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let frame = &mut state.ext.frame;
        match event {
            ext_image_copy_capture_frame_v1::Event::Transform {
                transform: WEnum::Value(transform),
            } => frame.transform = Some(transform),
            ext_image_copy_capture_frame_v1::Event::Ready => frame.outcome = Some(Ok(())),
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                frame.outcome = Some(Err(match reason {
                    WEnum::Value(FailureReason::BufferConstraints) => Failure::Constraints,
                    WEnum::Value(FailureReason::Stopped) => Failure::Stopped,
                    _ => Failure::Unknown,
                }));
            }
            _ => {}
        }
    }
}
