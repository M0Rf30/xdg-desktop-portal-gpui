//! Capturing through `zwlr_screencopy_manager_v1`, for compositors without
//! `ext-image-copy-capture-v1`: every frame is a new object that announces the buffer it
//! wants, and the first is copied as it is while the next ones wait for damage.

use std::io;

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_output::WlOutput, wl_shm::WlShm},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, Flags, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use super::{
    Format, FrameInfo, Link, ShmBuffer, State as Shared, ensure_buffer, fits, image::inverse,
    unsupported,
};

/// How often a failed frame is tried again before the output counts as lost.
const RETRIES: u32 = 3;

/// A buffer the compositor would take.
#[derive(Clone, Copy)]
struct Offer {
    format: Format,
    size: (u32, u32),
    stride: u32,
}

/// The events of the frame in flight.
#[derive(Default)]
pub struct FrameState {
    offers: Vec<Offer>,
    /// Version 3 ends the offers with `buffer_done`; before it, the first is the only one.
    offers_done: bool,
    y_invert: bool,
    ready: bool,
    failed: bool,
}

#[derive(Default)]
pub struct State {
    frame: FrameState,
}

pub struct Capture {
    manager: ZwlrScreencopyManagerV1,
    /// The monitor in [`Link::state`]'s list.
    output: usize,
    proxy: WlOutput,
    cursor: bool,
    /// No frame was copied yet, so there is no damage to wait for.
    first: bool,
}

impl Capture {
    /// Whether the compositor has the protocol.
    pub fn available(link: &Link) -> bool {
        link.globals.contents().with_list(|list| {
            list.iter()
                .any(|g| g.interface == ZwlrScreencopyManagerV1::interface().name)
        })
    }

    /// Finds the monitor and asks once what a frame looks like.
    pub fn open(
        link: &mut Link,
        name: &str,
        cursor: bool,
    ) -> io::Result<(Self, (u32, u32), Format)> {
        let manager: ZwlrScreencopyManagerV1 = link
            .globals
            .bind(&link.qh, 1..=3, ())
            .map_err(|e| unsupported(&format!("no screen capture protocol: {e}")))?;
        link.bind_outputs()?;
        let output = link.state.output(name).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("no output called {name}"))
        })?;
        let proxy = link.state.outputs[output].proxy.clone();
        let capture = Capture {
            manager,
            output,
            proxy,
            cursor,
            first: true,
        };
        let Some((frame, offer)) = capture.announce(link)? else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        frame.destroy();
        Ok((capture, offer.size, offer.format))
    }

    /// Starts a frame and waits for the buffer it wants; `None` when the compositor failed it.
    fn announce(&self, link: &mut Link) -> io::Result<Option<(ZwlrScreencopyFrameV1, Offer)>> {
        link.state.wlr.frame = FrameState::default();
        let frame = self
            .manager
            .capture_output(i32::from(self.cursor), &self.proxy, &link.qh, ());
        let versioned = self.manager.version() >= 3;
        let waited = link.wait(|s| {
            let f = &s.wlr.frame;
            f.failed
                || if versioned {
                    f.offers_done
                } else {
                    !f.offers.is_empty()
                }
        });
        let formats: Vec<Format> = link
            .state
            .wlr
            .frame
            .offers
            .iter()
            .map(|o| o.format)
            .collect();
        if let Err(e) = waited {
            frame.destroy();
            return Err(e);
        }
        if link.state.wlr.frame.failed {
            frame.destroy();
            return Ok(None);
        }
        let offer = Format::choose(&formats).and_then(|format| {
            link.state
                .wlr
                .frame
                .offers
                .iter()
                .find(|o| o.format == format)
                .copied()
        });
        match offer {
            Some(offer) => Ok(Some((frame, offer))),
            None => {
                frame.destroy();
                Err(unsupported("the compositor offers no shm format we handle"))
            }
        }
    }

    /// Takes the next frame into `buffer` and describes it, see [`super::ext::Capture::frame`].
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
        loop {
            link.refresh()?;
            if link.state.outputs[self.output].removed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let Some((frame, offer)) = self.announce(link)? else {
                failures += 1;
                if failures > RETRIES {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                continue;
            };
            (*size, *format) = (offer.size, offer.format);
            if !fits(len, stride, offer.size) {
                frame.destroy();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the destination is smaller than the frame",
                ));
            }
            if let Err(e) = ensure_buffer(link, shm, buffer, offer.size, offer.stride, offer.format)
            {
                frame.destroy();
                return Err(e);
            }
            let Some(shm_buffer) = buffer.as_ref() else {
                frame.destroy();
                return Err(io::Error::other("no buffer"));
            };
            if self.first || frame.version() < 2 {
                frame.copy(&shm_buffer.buffer);
            } else {
                frame.copy_with_damage(&shm_buffer.buffer);
            }
            let waited = link.wait(|s| s.wlr.frame.ready || s.wlr.frame.failed);
            frame.destroy();
            waited?;
            if link.state.wlr.frame.ready {
                self.first = false;
                return Ok(FrameInfo {
                    width: offer.size.0,
                    height: offer.size.1,
                    transform: inverse(link.state.outputs[self.output].transform),
                    y_invert: link.state.wlr.frame.y_invert,
                });
            }
            failures += 1;
            if failures > RETRIES {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
        }
    }

    pub fn destroy(&self) {
        self.manager.destroy();
    }
}

delegate_noop!(Shared: ignore ZwlrScreencopyManagerV1);

impl Dispatch<ZwlrScreencopyFrameV1, ()> for Shared {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let frame = &mut state.wlr.frame;
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                if let Some(format) = Format::from_wl(format) {
                    frame.offers.push(Offer {
                        format,
                        size: (width, height),
                        stride,
                    });
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => frame.offers_done = true,
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                frame.y_invert = match flags {
                    WEnum::Value(flags) => flags.contains(Flags::YInvert),
                    WEnum::Unknown(raw) => raw & Flags::YInvert.bits() != 0,
                };
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => frame.ready = true,
            zwlr_screencopy_frame_v1::Event::Failed => frame.failed = true,
            _ => {}
        }
    }
}
