//! A PipeWire video source node fed by a [`FrameSource`], for the ScreenCast portal on
//! compositors without the GNOME screen cast API.
//!
//! The node is a `Video/Source` stream that drives its own graph, the way
//! xdg-desktop-portal-wlr does it: it offers one raw format with a fixed size, a variable
//! frame rate (`0/1` plus a `max_framerate` cap) and memfd/memptr buffers, and every frame is
//! pushed with `pw_stream_trigger_process`, so the consumer sees exactly the frames the
//! compositor produced and nothing is generated while the screen is idle.
//!
//! Three kinds of threads cooperate, because PipeWire objects are `!Send` and a Wayland
//! capture blocks until the compositor has damage to report:
//!
//! - the *loop thread* owns the PipeWire main loop, the stream and every call into it;
//! - the *capture thread* blocks in [`FrameSource::next_frame`], paced to `max_fps`, and only
//!   runs while a consumer is streaming;
//! - whoever holds the [`Producer`].
//!
//! Frames travel through a three-buffer ring (the capture thread's scratch, a shared slot,
//! the loop thread's latest) exchanged by swapping, so a slow consumer costs no allocation
//! and the newest frame always wins. The loop thread keeps the latest frame to show it to a
//! consumer that starts after the screen has gone idle, and copies it into the dequeued
//! PipeWire buffer honouring that buffer's stride and the frame's row order.

use std::{
    cell::RefCell,
    io::{self, Cursor},
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{ChoiceValue, Object, Pod, Property, Value, serialize::PodSerializer},
        sys as spa_sys,
        utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes},
    },
    stream::{StreamFlags, StreamRc, StreamState},
};
use wayland_client::protocol::wl_output::Transform;

use crate::capture::{self, Format, FrameInfo};

/// Where [`Producer`] gets its pictures from. Implemented by [`crate::capture::Session`];
/// everything below it is agnostic of how the pixels are captured.
pub trait FrameSource: Send + 'static {
    /// The size of the buffers [`next_frame`](Self::next_frame) fills, in pixels.
    fn size(&self) -> (u32, u32);

    /// The pixel layout of those buffers.
    fn format(&self) -> Format;

    /// Blocks until the next picture is available and copies it into `dst`, rows of `stride`
    /// bytes. `InvalidInput` means `dst` is too small after a resize (read
    /// [`size`](Self::size) again); `BrokenPipe` means the source is gone for good.
    fn next_frame(&mut self, dst: &mut [u8], stride: usize) -> io::Result<FrameInfo>;

    /// A handle that makes a blocked [`next_frame`](Self::next_frame) fail with `BrokenPipe`
    /// from another thread, for sources that can be woken. Dropping the [`Producer`] uses it
    /// to release the source at once instead of whenever the next frame would have arrived.
    fn interrupter(&self) -> Option<Interrupter> {
        None
    }
}

/// See [`FrameSource::interrupter`].
pub type Interrupter = Box<dyn Fn() + Send + Sync>;

impl FrameSource for capture::Session {
    fn size(&self) -> (u32, u32) {
        capture::Session::size(self)
    }

    fn format(&self) -> Format {
        capture::Session::format(self)
    }

    fn next_frame(&mut self, dst: &mut [u8], stride: usize) -> io::Result<FrameInfo> {
        capture::Session::next_frame(self, dst, stride)
    }

    fn interrupter(&self) -> Option<Interrupter> {
        match self.interrupt() {
            Ok(interrupt) => Some(Box::new(move || interrupt.fire())),
            Err(e) => {
                log::debug!("PipeWire: the capture cannot be interrupted: {e}");
                None
            }
        }
    }
}

/// What the node is called and how fast it may deliver.
pub struct Spec {
    /// Becomes `node.name` and the node's description.
    pub name: String,
    /// The most frames per second to capture, 0 for no cap. A consumer asking for less wins.
    pub max_fps: u32,
}

/// A running PipeWire node. Dropping it destroys the node and stops the capture.
///
/// The capture thread is joined when the source can be interrupted (see
/// [`FrameSource::interrupter`]); otherwise it may sit in [`FrameSource::next_frame`] until the
/// next frame, and exits (dropping the source) as soon as that call returns.
pub struct Producer {
    node_id: u32,
    serial: Option<u64>,
    shared: Arc<Shared>,
    ender: Arc<Ender>,
    to_loop: pw::channel::Sender<Msg>,
    interrupter: Option<Interrupter>,
    /// The threads, joined on drop unless that would wait for the caller itself or for a
    /// source that cannot be woken.
    threads: Vec<JoinHandle<()>>,
}

impl Producer {
    /// Starts the node and blocks (up to five seconds) until PipeWire has created it and
    /// assigned its id.
    ///
    /// `on_end(reason)` runs once, on any thread, when the stream ends by itself: the source
    /// reports `BrokenPipe` or another fatal error, PipeWire drops the connection or puts the
    /// stream in error. It never runs because the producer was dropped, nor when `start` fails.
    pub fn start(spec: Spec, source: Box<dyn FrameSource>, on_end: OnEnd) -> io::Result<Producer> {
        let (width, height) = source.size();
        if width == 0 || height == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the source has no size",
            ));
        }
        let format = source.format();

        let shared = Arc::new(Shared::new(width, height, spec.max_fps));
        let ender = Arc::new(Ender::new(on_end));
        let (to_loop, from_producer) = pw::channel::channel::<Msg>();
        let (ready_tx, ready_rx) = mpsc::channel();

        let loop_thread = thread::Builder::new()
            .name("pipewire-stream".into())
            .spawn({
                let shared = shared.clone();
                let ender = ender.clone();
                let initial = Offer {
                    width,
                    height,
                    format,
                };
                move || {
                    run_loop(
                        spec,
                        initial,
                        shared.clone(),
                        ender,
                        from_producer,
                        ready_tx,
                    );
                    shared.halt();
                }
            })?;

        let interrupter = source.interrupter();
        let mut producer = Producer {
            node_id: 0,
            serial: None,
            shared: shared.clone(),
            ender: ender.clone(),
            to_loop: to_loop.clone(),
            interrupter,
            threads: vec![loop_thread],
        };

        let capture_thread = thread::Builder::new()
            .name("pipewire-capture".into())
            .spawn(move || capture_loop(source, shared, to_loop, ender))?;
        producer.threads.push(capture_thread);

        let failure = match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(started)) => {
                producer.node_id = started.node_id;
                producer.serial = started.serial;
                return Ok(producer);
            }
            Ok(Err(e)) => e,
            Err(mpsc::RecvTimeoutError::Timeout) => io::Error::new(
                io::ErrorKind::TimedOut,
                "PipeWire did not create the stream node in time",
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                io::Error::other("the PipeWire thread ended before the stream node was ready")
            }
        };
        // A loop thread stuck connecting to a hung daemon has not attached its channel and
        // never sees `Quit`, so the drop must not wait for it: detach it.
        drop(producer.threads.remove(0));
        Err(failure)
    }

    /// The PipeWire id of the node.
    pub fn node_id(&self) -> u32 {
        self.node_id
    }

    /// The node's `object.serial`, which unlike the id is never reused (ScreenCast v6
    /// `pipewire-serial`).
    pub fn serial(&self) -> Option<u64> {
        self.serial
    }

    /// The size of the source's buffers right now.
    pub fn size(&self) -> (u32, u32) {
        self.shared.size()
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.ender.mute();
        self.shared.halt();
        let _ = self.to_loop.send(Msg::Quit);
        let interruptible = match &self.interrupter {
            Some(interrupt) => {
                interrupt();
                true
            }
            None => false,
        };
        let me = thread::current().id();
        for (index, thread) in self.threads.drain(..).enumerate() {
            // `on_end` runs on one of these threads, and a producer dropped from there cannot
            // wait for itself: that thread ends as soon as the callback returns. The capture
            // thread (index 1) is only waited for when it is known to wake up.
            let waitable = thread.thread().id() != me && (index == 0 || interruptible);
            if waitable {
                let _ = thread.join();
            }
        }
    }
}

/// How long [`Producer::start`] waits for the node to appear.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// How many times in a row a source may say its buffer is too small, without its size having
/// changed, before it is considered broken: `size()` and `next_frame` disagree. Real resizes
/// are not counted, a window being dragged larger makes many in a row.
const MAX_RESIZE_RETRIES: u32 = 3;

/// The id of the core object in `core.error` events (`PW_ID_CORE`).
const PW_ID_CORE: u32 = 0;

/// Every format offered is a 32-bit packed one.
const BYTES_PER_PIXEL: usize = 4;

/// Rows of the buffers PipeWire allocates are aligned to this many bytes.
const STRIDE_ALIGN: usize = 16;

/// How often the loop thread checks whether the latest frame should be shown again.
const REPEAT_TICK: Duration = Duration::from_millis(100);

/// The longest the latest frame is left alone while nothing new is captured, in ticks.
const REPEAT_LONGEST: u32 = 10;

/// Messages to the loop thread.
enum Msg {
    /// The shared slot holds a frame the loop thread has not looked at yet.
    Frame,
    /// Leave the main loop and destroy the node.
    Quit,
}

/// What the loop thread reports once the node exists.
struct Started {
    node_id: u32,
    serial: Option<u64>,
}

/// The callback of [`Producer::start`] for a stream that ends by itself.
type OnEnd = Box<dyn FnOnce(String) + Send>;

/// Runs `on_end` at most once, unless the producer was dropped first.
struct Ender(Mutex<Option<OnEnd>>);

impl Ender {
    fn new(on_end: OnEnd) -> Self {
        Ender(Mutex::new(Some(on_end)))
    }

    fn end(&self, reason: String) {
        let callback = lock(&self.0).take();
        if let Some(callback) = callback {
            log::info!("PipeWire stream ended: {reason}");
            callback(reason);
        }
    }

    /// Drops the callback without running it.
    fn mute(&self) {
        lock(&self.0).take();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One captured picture and how to read it.
#[derive(Default)]
struct Frame {
    data: Vec<u8>,
    stride: usize,
    format: Option<Format>,
    info: Option<FrameInfo>,
}

/// What the capture thread waits for.
struct Gate {
    /// A consumer is pulling frames.
    streaming: bool,
    stop: bool,
    /// The frame rate cap in force: the spec's, lowered by what the consumer asked for.
    max_fps: u32,
}

/// State shared by the three threads.
struct Shared {
    gate: Mutex<Gate>,
    wake: Condvar,
    /// The newest frame, handed from the capture thread to the loop thread.
    slot: Mutex<Slot>,
    /// The source's size as `width << 32 | height`.
    size: AtomicU64,
}

struct Slot {
    frame: Frame,
    /// `frame` was published and the loop thread has not taken it yet.
    fresh: bool,
}

impl Shared {
    fn new(width: u32, height: u32, max_fps: u32) -> Self {
        Shared {
            gate: Mutex::new(Gate {
                streaming: false,
                stop: false,
                max_fps,
            }),
            wake: Condvar::new(),
            slot: Mutex::new(Slot {
                frame: Frame::default(),
                fresh: false,
            }),
            size: AtomicU64::new(pack_size(width, height)),
        }
    }

    fn size(&self) -> (u32, u32) {
        unpack_size(self.size.load(Ordering::Relaxed))
    }

    fn set_streaming(&self, streaming: bool) {
        lock(&self.gate).streaming = streaming;
        self.wake.notify_all();
    }

    fn set_max_fps(&self, max_fps: u32) {
        lock(&self.gate).max_fps = max_fps;
        self.wake.notify_all();
    }

    /// Stops the capture thread for good.
    fn halt(&self) {
        lock(&self.gate).stop = true;
        self.wake.notify_all();
    }

    /// Blocks until a frame may be captured: a consumer is streaming and the pacing allows it.
    /// False when the capture must stop.
    fn wait_turn(&self, pacer: &Pacer) -> bool {
        let mut gate = lock(&self.gate);
        loop {
            if gate.stop {
                return false;
            }
            if !gate.streaming {
                gate = self.wake.wait(gate).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let delay = pacer.delay(Instant::now(), gate.max_fps);
            if delay.is_zero() {
                return true;
            }
            gate = self
                .wake
                .wait_timeout(gate, delay)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

fn pack_size(width: u32, height: u32) -> u64 {
    u64::from(width) << 32 | u64::from(height)
}

fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// Spaces the captures out to at most `max_fps` per second.
#[derive(Default)]
struct Pacer {
    last: Option<Instant>,
}

impl Pacer {
    /// How long to wait from `now` before the next capture may start.
    fn delay(&self, now: Instant, max_fps: u32) -> Duration {
        let (Some(last), true) = (self.last, max_fps > 0) else {
            return Duration::ZERO;
        };
        let due = last + Duration::from_secs(1) / max_fps;
        due.saturating_duration_since(now)
    }

    fn mark(&mut self, now: Instant) {
        self.last = Some(now);
    }
}

/// The frame rate cap to apply: the spec's and the consumer's `max_framerate`, whichever
/// is lower among those set (0 is unset).
fn effective_fps(spec_fps: u32, consumer: Fraction) -> u32 {
    let consumer = if consumer.denom == 0 {
        0
    } else {
        consumer.num.div_ceil(consumer.denom)
    };
    match (spec_fps, consumer) {
        (0, c) => c,
        (s, 0) => s,
        (s, c) => s.min(c),
    }
}

/// The SPA format with the same bytes in memory as the `wl_shm` one.
fn spa_format(format: Format) -> VideoFormat {
    match format {
        Format::Argb8888 => VideoFormat::BGRA,
        Format::Xrgb8888 => VideoFormat::BGRx,
        Format::Abgr8888 => VideoFormat::RGBA,
        Format::Xbgr8888 => VideoFormat::RGBx,
    }
}

/// `SPA_META_VideoTransform` carries the transform that was *applied* to the buffer (spa
/// `meta.h`), numbered like `wl_output.transform`. `FrameInfo::transform` is the opposite, the
/// one a consumer applies to get the picture upright, so the meta gets its inverse.
fn video_transform(transform: Transform) -> u32 {
    match transform {
        Transform::Normal => 0,
        Transform::_90 => 1,
        Transform::_180 => 2,
        Transform::_270 => 3,
        Transform::Flipped => 4,
        Transform::Flipped90 => 5,
        Transform::Flipped180 => 6,
        Transform::Flipped270 => 7,
        _ => 0,
    }
}

/// The row stride PipeWire buffers of a frame this wide use.
fn buffer_stride(width: u32) -> usize {
    (width as usize * BYTES_PER_PIXEL).next_multiple_of(STRIDE_ALIGN)
}

/// Copies up to `rows` rows of `row_bytes` bytes from `src` to `dst`, reversing their order
/// when `y_invert`. Stops early when either side has fewer rows than asked for; returns how
/// many rows were copied.
fn copy_rows(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    row_bytes: usize,
    rows: usize,
    y_invert: bool,
) -> usize {
    let fit = |len: usize, stride: usize| {
        if stride == 0 || len < row_bytes {
            0
        } else {
            (len - row_bytes) / stride + 1
        }
    };
    let rows = rows
        .min(fit(src.len(), src_stride))
        .min(fit(dst.len(), dst_stride));
    for y in 0..rows {
        let from = if y_invert { rows - 1 - y } else { y } * src_stride;
        let to = y * dst_stride;
        dst[to..to + row_bytes].copy_from_slice(&src[from..from + row_bytes]);
    }
    rows
}

/// Decides when the loop thread shows the latest frame again while the capture has nothing
/// new.
///
/// The compositor reports frames on damage only, so a still screen produces none, while a
/// consumer that links to the node a moment after it started streaming (every consumer does)
/// misses the one frame there was and would wait for the next window update. Showing the
/// latest frame again, at growing intervals up to [`REPEAT_LONGEST`] ticks, gets every
/// consumer a picture without capturing anything.
#[derive(Default)]
struct Repeater {
    /// Ticks since the frame was last shown.
    waited: u32,
    /// The next tick is a partial one: the timer is not synchronised with the frames.
    partial: bool,
    /// Ticks to wait before showing it again.
    wait: u32,
    /// The wait after a new frame.
    first: u32,
}

impl Repeater {
    /// A new frame was shown: repeat it after `first` ticks (at least one).
    fn restart(&mut self, first: u32) {
        self.first = first.max(1);
        self.waited = 0;
        self.partial = true;
        self.wait = self.first;
    }

    /// One tick passed; true when the latest frame is due again.
    fn tick(&mut self) -> bool {
        if std::mem::take(&mut self.partial) {
            return false;
        }
        self.waited += 1;
        if self.waited < self.wait {
            return false;
        }
        self.waited = 0;
        self.wait = (self.wait * 2).min(REPEAT_LONGEST.max(self.first));
        true
    }
}

/// The ticks that fit in two frame intervals at `max_fps`: a repeat must not outpace a
/// consumer that is capped to a slow rate.
fn repeat_first_wait(max_fps: u32) -> u32 {
    if max_fps == 0 {
        return 1;
    }
    let interval = Duration::from_secs(2) / max_fps;
    interval.div_duration_f64(REPEAT_TICK).ceil() as u32
}

/// What the consumer sees in `EnumFormat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Offer {
    width: u32,
    height: u32,
    format: Format,
}

/// What the consumer settled on and the buffers hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Negotiated {
    width: u32,
    height: u32,
    format: VideoFormat,
    stride: usize,
}

fn serialize(object: Object) -> io::Result<Vec<u8>> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|e| io::Error::other(format!("cannot build a stream parameter: {e:?}")))
}

fn int_choice_range(default: i32, min: i32, max: i32) -> Value {
    Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range { default, min, max },
    )))
}

/// The one format the node offers: fixed pixel format and size, variable rate capped at
/// `max_fps` (omitted when 0).
fn enum_format(offer: Offer, max_fps: u32) -> Object {
    let mut properties = vec![
        Property::new(
            FormatProperties::MediaType.as_raw(),
            Value::Id(Id(MediaType::Video.as_raw())),
        ),
        Property::new(
            FormatProperties::MediaSubtype.as_raw(),
            Value::Id(Id(MediaSubtype::Raw.as_raw())),
        ),
        Property::new(
            FormatProperties::VideoFormat.as_raw(),
            Value::Id(Id(spa_format(offer.format).as_raw())),
        ),
        Property::new(
            FormatProperties::VideoSize.as_raw(),
            Value::Rectangle(Rectangle {
                width: offer.width,
                height: offer.height,
            }),
        ),
        Property::new(
            FormatProperties::VideoFramerate.as_raw(),
            Value::Fraction(Fraction { num: 0, denom: 1 }),
        ),
    ];
    if max_fps > 0 {
        properties.push(Property::new(
            FormatProperties::VideoMaxFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                    min: Fraction { num: 1, denom: 1 },
                    max: Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                },
            ))),
        ));
    }
    Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties,
    }
}

/// Plain memory buffers, two to eight of them, sized for the negotiated format.
fn buffers_param(negotiated: &Negotiated) -> Object {
    let stride = negotiated.stride as i32;
    let size = stride * negotiated.height as i32;
    let memory = (1i32 << spa::buffer::DataType::MemFd.as_raw())
        | (1i32 << spa::buffer::DataType::MemPtr.as_raw());
    Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(
                spa_sys::SPA_PARAM_BUFFERS_buffers,
                int_choice_range(4, 2, 8),
            ),
            Property::new(spa_sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            Property::new(spa_sys::SPA_PARAM_BUFFERS_size, Value::Int(size)),
            Property::new(spa_sys::SPA_PARAM_BUFFERS_stride, Value::Int(stride)),
            Property::new(
                spa_sys::SPA_PARAM_BUFFERS_align,
                Value::Int(STRIDE_ALIGN as i32),
            ),
            Property::new(
                spa_sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: memory,
                        flags: Vec::new(),
                    },
                ))),
            ),
        ],
    }
}

/// Asks for a buffer metadata block of `size` bytes.
fn meta_param(meta_type: u32, size: usize) -> Object {
    Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(spa_sys::SPA_PARAM_META_type, Value::Id(Id(meta_type))),
            Property::new(spa_sys::SPA_PARAM_META_size, Value::Int(size as i32)),
        ],
    }
}

/// Everything the stream is told after the format is settled.
fn negotiated_params(negotiated: &Negotiated) -> io::Result<Vec<Vec<u8>>> {
    [
        buffers_param(negotiated),
        meta_param(
            spa_sys::SPA_META_Header,
            std::mem::size_of::<spa_sys::spa_meta_header>(),
        ),
        meta_param(
            spa_sys::SPA_META_VideoCrop,
            std::mem::size_of::<spa_sys::spa_meta_region>(),
        ),
        meta_param(
            spa_sys::SPA_META_VideoTransform,
            std::mem::size_of::<spa_sys::spa_meta_videotransform>(),
        ),
    ]
    .into_iter()
    .map(serialize)
    .collect()
}

fn update_params(stream: &pw::stream::Stream, params: &[Vec<u8>]) -> io::Result<()> {
    let mut pods = Vec::with_capacity(params.len());
    for bytes in params {
        pods.push(
            Pod::from_bytes(bytes)
                .ok_or_else(|| io::Error::other("a stream parameter is not a valid pod"))?,
        );
    }
    stream
        .update_params(&mut pods)
        .map_err(|e| io::Error::other(format!("cannot update the stream parameters: {e}")))
}

/// Nanoseconds on `CLOCK_MONOTONIC`, the clock PipeWire timestamps use. The timespec fields
/// are narrower than `i64` on 32-bit targets, hence the conversions.
#[allow(clippy::useless_conversion)]
fn monotonic_ns() -> i64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec and CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    i64::from(now.tv_sec) * 1_000_000_000 + i64::from(now.tv_nsec)
}

/// The loop thread's state, shared by the stream, core and channel callbacks. Borrows are
/// kept short: no stream call that can emit an event runs while one is held.
struct Stage {
    shared: Arc<Shared>,
    ender: Arc<Ender>,
    mainloop: pw::main_loop::MainLoopRc,
    spec_fps: u32,
    /// The frame rate cap in force.
    max_fps: u32,
    repeater: Repeater,
    /// Answered with the node once it exists; startup failures go here instead of `ender`.
    started: Option<mpsc::Sender<io::Result<Started>>>,
    offer: Offer,
    negotiated: Option<Negotiated>,
    /// The newest frame taken from the slot.
    latest: Frame,
    seq: u64,
}

impl Stage {
    /// The stream cannot go on: report it to whoever is waiting, then leave the loop.
    fn fail(&mut self, reason: String) {
        match self.started.take() {
            Some(started) => {
                log::warn!("PipeWire stream failed to start: {reason}");
                let _ = started.send(Err(io::Error::other(reason)));
            }
            None => self.ender.end(reason),
        }
        self.shared.halt();
        self.mainloop.quit();
    }

    /// Takes the frame the capture thread published, if any. Returns the offer to renegotiate
    /// when the frame no longer matches the current one.
    fn take_frame(&mut self) -> Option<Offer> {
        {
            let mut slot = lock(&self.shared.slot);
            if !slot.fresh {
                return None;
            }
            slot.fresh = false;
            std::mem::swap(&mut slot.frame, &mut self.latest);
        }
        let first = repeat_first_wait(self.max_fps);
        self.repeater.restart(first);
        let (info, format) = (self.latest.info?, self.latest.format?);
        let wanted = Offer {
            width: info.width,
            height: info.height,
            format,
        };
        (wanted != self.offer).then(|| {
            self.offer = wanted;
            wanted
        })
    }

    /// The periodic check: shows the latest frame again when [`Repeater`] says so. True when a
    /// buffer was queued.
    fn repeat(&mut self, stream: &pw::stream::Stream) -> bool {
        if stream.state() != StreamState::Streaming || !self.repeater.tick() {
            return false;
        }
        self.present(stream)
    }

    /// Copies the latest frame into a free buffer and queues it, true when a buffer was queued.
    fn present(&mut self, stream: &pw::stream::Stream) -> bool {
        let (Some(negotiated), Some(info), Some(format)) =
            (self.negotiated, self.latest.info, self.latest.format)
        else {
            return false;
        };
        if stream.state() != StreamState::Streaming
            || (info.width, info.height) != (negotiated.width, negotiated.height)
            || spa_format(format) != negotiated.format
        {
            return false;
        }
        // SAFETY: the pointer comes from this stream and is queued back below.
        let buffer = unsafe { stream.dequeue_raw_buffer() };
        if buffer.is_null() {
            log::debug!("PipeWire: no free buffer, the consumer is behind; frame dropped");
            return false;
        }
        self.seq += 1;
        // SAFETY: `buffer` was just dequeued from `stream`, so it and everything it points to
        // is valid and exclusively ours until it is queued back.
        unsafe {
            fill_buffer(
                buffer,
                &self.latest,
                info,
                &negotiated,
                self.seq,
                monotonic_ns(),
            );
            stream.queue_raw_buffer(buffer);
        }
        true
    }
}

/// Writes `frame` and its metadata into the PipeWire buffer.
///
/// # Safety
///
/// `buffer` must be a buffer dequeued from a stream and not yet queued back.
unsafe fn fill_buffer(
    buffer: *mut pw::sys::pw_buffer,
    frame: &Frame,
    info: FrameInfo,
    negotiated: &Negotiated,
    seq: u64,
    pts: i64,
) {
    // SAFETY: per the contract of this function every pointer below belongs to the buffer.
    unsafe {
        let spa_buffer = (*buffer).buffer;
        if spa_buffer.is_null() || (*spa_buffer).n_datas == 0 || (*spa_buffer).datas.is_null() {
            return;
        }
        let data = &mut *(*spa_buffer).datas;
        if data.data.is_null() || data.chunk.is_null() {
            return;
        }
        let dst = std::slice::from_raw_parts_mut(data.data.cast::<u8>(), data.maxsize as usize);
        let rows = copy_rows(
            &frame.data,
            frame.stride,
            dst,
            negotiated.stride,
            info.width as usize * BYTES_PER_PIXEL,
            info.height as usize,
            info.y_invert,
        );
        let chunk = &mut *data.chunk;
        chunk.offset = 0;
        chunk.size = (rows * negotiated.stride) as u32;
        chunk.stride = negotiated.stride as i32;
        chunk.flags = 0;

        let header = spa_sys::spa_buffer_find_meta_data(
            spa_buffer,
            spa_sys::SPA_META_Header,
            std::mem::size_of::<spa_sys::spa_meta_header>(),
        )
        .cast::<spa_sys::spa_meta_header>();
        if let Some(header) = header.as_mut() {
            header.flags = 0;
            header.offset = 0;
            header.pts = pts;
            header.dts_offset = 0;
            header.seq = seq;
        }
        let crop = spa_sys::spa_buffer_find_meta_data(
            spa_buffer,
            spa_sys::SPA_META_VideoCrop,
            std::mem::size_of::<spa_sys::spa_meta_region>(),
        )
        .cast::<spa_sys::spa_meta_region>();
        if let Some(crop) = crop.as_mut() {
            crop.region.position = spa_sys::spa_point { x: 0, y: 0 };
            crop.region.size = Rectangle {
                width: info.width,
                height: info.height,
            };
        }
        let transform = spa_sys::spa_buffer_find_meta_data(
            spa_buffer,
            spa_sys::SPA_META_VideoTransform,
            std::mem::size_of::<spa_sys::spa_meta_videotransform>(),
        )
        .cast::<spa_sys::spa_meta_videotransform>();
        if let Some(transform) = transform.as_mut() {
            transform.transform = video_transform(crate::capture::image::inverse(info.transform));
        }
    }
}

/// The node's `object.serial`, as the stream's properties report it once connected.
fn serial_of(stream: &pw::stream::Stream) -> Option<u64> {
    stream
        .properties()
        .get(*pw::keys::OBJECT_SERIAL)?
        .parse()
        .ok()
}

/// The loop thread: builds the node, reports it through `ready`, and serves the stream until
/// told to quit or the stream ends.
fn run_loop(
    spec: Spec,
    initial: Offer,
    shared: Arc<Shared>,
    ender: Arc<Ender>,
    from_producer: pw::channel::Receiver<Msg>,
    ready: mpsc::Sender<io::Result<Started>>,
) {
    pw::init();
    if let Err(e) = serve(spec, initial, shared, ender, from_producer, &ready) {
        let _ = ready.send(Err(e));
    }
}

fn serve(
    spec: Spec,
    initial: Offer,
    shared: Arc<Shared>,
    ender: Arc<Ender>,
    from_producer: pw::channel::Receiver<Msg>,
    ready: &mpsc::Sender<io::Result<Started>>,
) -> io::Result<()> {
    let pw_error = |what: &str, e: pw::Error| io::Error::other(format!("{what}: {e}"));
    let mainloop =
        pw::main_loop::MainLoopRc::new(None).map_err(|e| pw_error("cannot create the loop", e))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| pw_error("cannot create the PipeWire context", e))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| pw_error("cannot connect to PipeWire", e))?;

    let stage = Rc::new(RefCell::new(Stage {
        shared: shared.clone(),
        ender,
        mainloop: mainloop.clone(),
        spec_fps: spec.max_fps,
        max_fps: spec.max_fps,
        repeater: Repeater::default(),
        started: Some(ready.clone()),
        offer: initial,
        negotiated: None,
        latest: Frame::default(),
        seq: 0,
    }));

    let _core_listener = core
        .add_listener_local()
        .error({
            let stage = stage.clone();
            move |id, _seq, res, message| {
                if id == PW_ID_CORE && res == -libc::EPIPE {
                    stage
                        .borrow_mut()
                        .fail("the PipeWire connection was lost".into());
                } else {
                    log::warn!("PipeWire error on object {id}: {message} ({res})");
                }
            }
        })
        .register();

    let stream = StreamRc::new(
        core.clone(),
        &spec.name,
        properties! {
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_NAME => spec.name.as_str(),
            *pw::keys::NODE_DESCRIPTION => spec.name.as_str(),
        },
    )
    .map_err(|e| pw_error("cannot create the stream", e))?;

    let _stream_listener = stream
        .add_local_listener_with_user_data(())
        .state_changed({
            let stage = stage.clone();
            move |stream, _, old, new| {
                log::debug!("PipeWire stream state: {old:?} -> {new:?}");
                match new {
                    StreamState::Paused => {
                        let started = stage.borrow_mut().started.take();
                        if let Some(started) = started {
                            let _ = started.send(Ok(Started {
                                node_id: stream.node_id(),
                                serial: serial_of(stream),
                            }));
                        }
                        if old == StreamState::Streaming {
                            stage.borrow().shared.set_streaming(false);
                        }
                    }
                    StreamState::Streaming => {
                        let shared = stage.borrow().shared.clone();
                        shared.set_streaming(true);
                        let presented = {
                            let mut stage = stage.borrow_mut();
                            let first = repeat_first_wait(stage.max_fps);
                            stage.repeater.restart(first);
                            stage.present(stream)
                        };
                        if presented {
                            trigger(stream);
                        }
                    }
                    StreamState::Error(message) => {
                        stage
                            .borrow_mut()
                            .fail(format!("PipeWire stream error: {message}"));
                    }
                    StreamState::Unconnected
                        if matches!(old, StreamState::Paused | StreamState::Streaming) =>
                    {
                        stage
                            .borrow_mut()
                            .fail("PipeWire disconnected the stream".into());
                    }
                    StreamState::Unconnected | StreamState::Connecting => {}
                }
            }
        })
        .param_changed({
            let stage = stage.clone();
            move |stream, _, id, param| {
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let Some(param) = param else {
                    stage.borrow_mut().negotiated = None;
                    return;
                };
                if !matches!(
                    format_utils::parse_format(param),
                    Ok((MediaType::Video, MediaSubtype::Raw))
                ) {
                    return;
                }
                let mut info = VideoInfoRaw::new();
                if info.parse(param).is_err() {
                    return;
                }
                let size = info.size();
                let negotiated = Negotiated {
                    width: size.width,
                    height: size.height,
                    format: info.format(),
                    stride: buffer_stride(size.width),
                };
                let fps = {
                    let mut stage = stage.borrow_mut();
                    stage.negotiated = Some(negotiated);
                    stage.max_fps = effective_fps(stage.spec_fps, info.max_framerate());
                    stage.max_fps
                };
                stage.borrow().shared.set_max_fps(fps);
                log::debug!(
                    "PipeWire format: {}x{} {:?}, up to {fps} fps",
                    size.width,
                    size.height,
                    negotiated.format
                );
                if let Err(e) =
                    negotiated_params(&negotiated).and_then(|params| update_params(stream, &params))
                {
                    stage.borrow_mut().fail(e.to_string());
                }
            }
        })
        .register()
        .map_err(|e| pw_error("cannot listen to the stream", e))?;

    let format = serialize(enum_format(initial, spec.max_fps))?;
    let mut params = [Pod::from_bytes(&format)
        .ok_or_else(|| io::Error::other("the stream format is not a valid pod"))?];
    // PipeWire allocates the buffers from the Buffers parameter and maps them. Handing out
    // memfds ourselves (ALLOC_BUFFERS) would only pay off for dmabufs, which this node
    // never offers.
    stream
        .connect(
            Direction::Output,
            None,
            StreamFlags::DRIVER | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| pw_error("cannot connect the stream", e))?;

    let _messages = from_producer.attach(mainloop.loop_(), {
        let stage = stage.clone();
        let stream = stream.clone();
        let mainloop = mainloop.clone();
        move |msg| match msg {
            Msg::Quit => mainloop.quit(),
            Msg::Frame => {
                let renegotiate = stage.borrow_mut().take_frame();
                if let Some(offer) = renegotiate {
                    let max_fps = stage.borrow().spec_fps;
                    log::debug!(
                        "PipeWire: the source is now {}x{} {:?}",
                        offer.width,
                        offer.height,
                        offer.format
                    );
                    let renegotiated = serialize(enum_format(offer, max_fps))
                        .and_then(|bytes| update_params(&stream, &[bytes]));
                    if let Err(e) = renegotiated {
                        stage.borrow_mut().fail(e.to_string());
                    }
                }
                let presented = stage.borrow_mut().present(&stream);
                if presented {
                    trigger(&stream);
                }
            }
        }
    });

    // The state callback answers `ready` with the node id once the stream is Paused.
    let _repeat = mainloop.loop_().add_timer({
        let stage = stage.clone();
        let stream = stream.clone();
        move |_| {
            let presented = stage.borrow_mut().repeat(&stream);
            if presented {
                trigger(&stream);
            }
        }
    });
    _repeat.update_timer(Some(REPEAT_TICK), Some(REPEAT_TICK));

    mainloop.run();
    Ok(())
}

/// Starts a graph cycle so the consumer receives the buffer just queued.
fn trigger(stream: &pw::stream::Stream) {
    if let Err(e) = stream.trigger_process() {
        log::debug!("PipeWire: cannot trigger the graph: {e}");
    }
}

/// The capture thread: pulls frames while a consumer streams, never faster than the cap.
fn capture_loop(
    mut source: Box<dyn FrameSource>,
    shared: Arc<Shared>,
    to_loop: pw::channel::Sender<Msg>,
    ender: Arc<Ender>,
) {
    let mut scratch = Frame::default();
    let mut pacer = Pacer::default();
    let mut retries = 0;
    let reason = loop {
        if !shared.wait_turn(&pacer) {
            return;
        }
        let (width, height) = source.size();
        shared
            .size
            .store(pack_size(width, height), Ordering::Relaxed);
        let stride = width as usize * BYTES_PER_PIXEL;
        scratch.data.resize(stride * height as usize, 0);
        match source.next_frame(&mut scratch.data, stride) {
            Ok(info) => {
                retries = 0;
                pacer.mark(Instant::now());
                scratch.stride = stride;
                // Read after the call: the source may have switched shm format at this frame.
                scratch.format = Some(source.format());
                scratch.info = Some(info);
                let was_fresh = {
                    let mut slot = lock(&shared.slot);
                    std::mem::swap(&mut slot.frame, &mut scratch);
                    std::mem::replace(&mut slot.fresh, true)
                };
                // A notification is already on its way when the loop thread has not taken the
                // previous frame; it will find this one instead.
                if !was_fresh && to_loop.send(Msg::Frame).is_err() {
                    return;
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::InvalidInput
                    && (source.size() != (width, height) || retries < MAX_RESIZE_RETRIES) =>
            {
                if source.size() == (width, height) {
                    retries += 1;
                }
                log::debug!("PipeWire: the source was resized ({e}), capturing again");
            }
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                break "the captured source is gone".to_string();
            }
            Err(e) => break format!("capture failed: {e}"),
        }
    };
    ender.end(reason);
    shared.halt();
    let _ = to_loop.send(Msg::Quit);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn formats_keep_their_byte_order() {
        assert_eq!(spa_format(Format::Argb8888), VideoFormat::BGRA);
        assert_eq!(spa_format(Format::Xrgb8888), VideoFormat::BGRx);
        assert_eq!(spa_format(Format::Abgr8888), VideoFormat::RGBA);
        assert_eq!(spa_format(Format::Xbgr8888), VideoFormat::RGBx);
    }

    #[test]
    fn transforms_map_to_the_spa_numbering() {
        assert_eq!(video_transform(Transform::Normal), 0);
        assert_eq!(video_transform(Transform::_270), 3);
        assert_eq!(video_transform(Transform::Flipped), 4);
        assert_eq!(video_transform(Transform::Flipped270), 7);
    }

    #[test]
    fn meta_carries_the_applied_transform() {
        use crate::capture::image::inverse;
        // A frame that must be turned `_90` to be upright was captured as `_270`.
        assert_eq!(video_transform(inverse(Transform::_90)), 3);
        assert_eq!(video_transform(inverse(Transform::_270)), 1);
        assert_eq!(video_transform(inverse(Transform::Flipped90)), 5);
    }

    #[test]
    fn strides_are_aligned_to_sixteen_bytes() {
        assert_eq!(buffer_stride(1920), 7680);
        assert_eq!(buffer_stride(1366), 5472);
        assert_eq!(buffer_stride(1), 16);
    }

    #[test]
    fn rows_are_copied_into_the_wider_stride() {
        let src = [1, 2, 3, 4, 5, 6, 7, 8];
        let mut dst = [0xff; 12];
        assert_eq!(copy_rows(&src, 4, &mut dst, 6, 4, 2, false), 2);
        assert_eq!(dst, [1, 2, 3, 4, 0xff, 0xff, 5, 6, 7, 8, 0xff, 0xff]);
    }

    #[test]
    fn bottom_up_frames_are_flipped() {
        let src = [1, 1, 2, 2, 3, 3];
        let mut dst = [0; 6];
        assert_eq!(copy_rows(&src, 2, &mut dst, 2, 2, 3, true), 3);
        assert_eq!(dst, [3, 3, 2, 2, 1, 1]);
    }

    #[test]
    fn copying_stops_at_the_shorter_side() {
        let src = [1u8; 12];
        let mut dst = [0u8; 8];
        // The destination holds two 4-byte rows only.
        assert_eq!(copy_rows(&src, 4, &mut dst, 4, 4, 3, false), 2);
        // A source cut inside its last row loses that row.
        let mut dst = [0u8; 12];
        assert_eq!(copy_rows(&src[..10], 4, &mut dst, 4, 4, 3, false), 2);
        assert_eq!(copy_rows(&[], 4, &mut dst, 4, 4, 3, false), 0);
        assert_eq!(copy_rows(&src, 0, &mut dst, 4, 4, 3, false), 0);
    }

    #[test]
    fn the_last_row_needs_no_padding() {
        // Stride 8 but only 4 meaningful bytes in the final row.
        let src = [1, 1, 1, 1, 0, 0, 0, 0, 2, 2, 2, 2];
        let mut dst = [0u8; 8];
        assert_eq!(copy_rows(&src, 8, &mut dst, 4, 4, 2, false), 2);
        assert_eq!(dst, [1, 1, 1, 1, 2, 2, 2, 2]);
    }

    #[test]
    fn pacing_waits_out_the_frame_interval() {
        let start = Instant::now();
        let mut pacer = Pacer::default();
        assert_eq!(pacer.delay(start, 30), Duration::ZERO);
        pacer.mark(start);
        let interval = Duration::from_secs(1) / 30;
        assert_eq!(pacer.delay(start, 30), interval);
        assert_eq!(
            pacer.delay(start + Duration::from_millis(10), 30),
            interval - Duration::from_millis(10)
        );
        assert_eq!(pacer.delay(start + interval, 30), Duration::ZERO);
        assert_eq!(
            pacer.delay(start + Duration::from_secs(5), 30),
            Duration::ZERO
        );
    }

    #[test]
    fn no_cap_means_no_pacing() {
        let now = Instant::now();
        let mut pacer = Pacer::default();
        pacer.mark(now);
        assert_eq!(pacer.delay(now, 0), Duration::ZERO);
    }

    #[test]
    fn the_lower_frame_rate_cap_wins() {
        let rate = |num, denom| Fraction { num, denom };
        assert_eq!(effective_fps(30, rate(60, 1)), 30);
        assert_eq!(effective_fps(60, rate(25, 1)), 25);
        assert_eq!(effective_fps(0, rate(25, 1)), 25);
        assert_eq!(effective_fps(30, rate(0, 1)), 30);
        assert_eq!(effective_fps(30, rate(0, 0)), 30);
        assert_eq!(effective_fps(0, rate(0, 1)), 0);
        assert_eq!(effective_fps(60, rate(30000, 1001)), 30);
    }

    #[test]
    fn a_still_screen_is_shown_again_at_growing_intervals() {
        let mut repeater = Repeater::default();
        repeater.restart(1);
        let due: Vec<u32> = (1..=60).filter(|_| repeater.tick()).collect();
        assert_eq!(due, [2, 4, 8, 16, 26, 36, 46, 56]);
        // A new frame starts the schedule over.
        repeater.restart(1);
        assert!(!repeater.tick(), "the first tick is partial");
        assert!(repeater.tick());
    }

    #[test]
    fn a_slow_cap_postpones_the_first_repeat() {
        assert_eq!(repeat_first_wait(0), 1);
        assert_eq!(repeat_first_wait(60), 1);
        assert_eq!(repeat_first_wait(10), 2);
        assert_eq!(repeat_first_wait(5), 4);
        let mut repeater = Repeater::default();
        repeater.restart(repeat_first_wait(1));
        let first = (1..).find(|_| repeater.tick()).expect("due at some point");
        assert_eq!(first, 21);
        // The wait never shrinks below the first one.
        let second = (1..).find(|_| repeater.tick()).expect("due again");
        assert_eq!(second, 20);
    }

    #[test]
    fn sizes_survive_packing() {
        assert_eq!(unpack_size(pack_size(7680, 4320)), (7680, 4320));
        assert_eq!(unpack_size(pack_size(u32::MAX, 1)), (u32::MAX, 1));
    }

    #[test]
    fn the_offered_format_parses_back() {
        let offer = Offer {
            width: 2560,
            height: 1440,
            format: Format::Xrgb8888,
        };
        let bytes = serialize(enum_format(offer, 0)).expect("serialize");
        let pod = Pod::from_bytes(&bytes).expect("pod");
        assert!(matches!(
            format_utils::parse_format(pod),
            Ok((MediaType::Video, MediaSubtype::Raw))
        ));
        let mut info = VideoInfoRaw::new();
        info.parse(pod).expect("parse");
        assert_eq!(info.format(), VideoFormat::BGRx);
        assert_eq!((info.size().width, info.size().height), (2560, 1440));
        assert_eq!(info.framerate().num, 0);
    }

    #[test]
    fn the_frame_rate_cap_is_part_of_the_offer() {
        let offer = Offer {
            width: 64,
            height: 64,
            format: Format::Argb8888,
        };
        let capped = serialize(enum_format(offer, 24)).expect("serialize");
        let uncapped = serialize(enum_format(offer, 0)).expect("serialize");
        assert!(capped.len() > uncapped.len());
    }

    #[test]
    fn buffer_params_describe_the_negotiated_frame() {
        let negotiated = Negotiated {
            width: 100,
            height: 50,
            format: VideoFormat::BGRx,
            stride: buffer_stride(100),
        };
        let object = buffers_param(&negotiated);
        let int = |key: u32| {
            object
                .properties
                .iter()
                .find(|p| p.key == key)
                .and_then(|p| match p.value {
                    Value::Int(v) => Some(v),
                    _ => None,
                })
        };
        assert_eq!(int(spa_sys::SPA_PARAM_BUFFERS_stride), Some(400));
        assert_eq!(int(spa_sys::SPA_PARAM_BUFFERS_size), Some(400 * 50));
        assert_eq!(int(spa_sys::SPA_PARAM_BUFFERS_blocks), Some(1));
        negotiated_params(&negotiated).expect("every parameter serializes");
    }

    /// A moving test pattern: pixel (x, y) of frame n is `[n, x, y, 255]`.
    struct Pattern {
        frame: u8,
        y_invert: bool,
        size: (u32, u32),
        /// After this many frames the source grows to the given size, the way an output
        /// changing mode does: the first call with the stale buffer fails with `InvalidInput`.
        grow: Option<(u8, (u32, u32))>,
        calls: Arc<AtomicUsize>,
    }

    impl Pattern {
        fn new() -> Self {
            Pattern {
                frame: 0,
                y_invert: false,
                size: (320, 180),
                grow: None,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl FrameSource for Pattern {
        fn size(&self) -> (u32, u32) {
            self.size
        }

        fn format(&self) -> Format {
            Format::Xrgb8888
        }

        fn next_frame(&mut self, dst: &mut [u8], stride: usize) -> io::Result<FrameInfo> {
            thread::sleep(Duration::from_millis(20));
            self.calls.fetch_add(1, Ordering::Relaxed);
            if let Some((at, size)) = self.grow
                && self.frame == at
            {
                self.size = size;
                self.grow = None;
                return Err(io::ErrorKind::InvalidInput.into());
            }
            self.frame = self.frame.wrapping_add(1);
            let (width, height) = (self.size.0 as usize, self.size.1 as usize);
            for y in 0..height {
                for x in 0..width {
                    // Bottom-up frames store the picture's top row last.
                    let row = if self.y_invert { height - 1 - y } else { y };
                    dst[row * stride + x * 4..][..4]
                        .copy_from_slice(&[self.frame, x as u8, y as u8, 255]);
                }
            }
            Ok(FrameInfo {
                width: self.size.0,
                height: self.size.1,
                transform: Transform::Normal,
                y_invert: self.y_invert,
            })
        }
    }

    /// What the in-process consumer observed.
    enum Seen {
        /// The `object.serial` the registry reports for the node.
        Serial(u64),
        /// A frame: its first pixel's frame counter, the pixel at (x, y) = (5, 7) and its
        /// height in rows.
        Frame {
            counter: u8,
            pixel: [u8; 4],
            rows: u32,
        },
    }

    /// Connects to `node` like a screen cast consumer would and reports what it sees until
    /// the returned sender is used.
    fn consume(
        node: u32,
        serial: Option<u64>,
    ) -> (
        mpsc::Receiver<Seen>,
        pw::channel::Sender<()>,
        JoinHandle<()>,
    ) {
        let (seen_tx, seen_rx) = mpsc::channel();
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let thread = thread::spawn(move || {
            pw::init();
            let mainloop = pw::main_loop::MainLoopRc::new(None).expect("loop");
            let context = pw::context::ContextRc::new(&mainloop, None).expect("context");
            let core = context.connect_rc(None).expect("core");

            let registry = core.get_registry_rc().expect("registry");
            let _registry_listener = registry
                .add_listener_local()
                .global({
                    let seen = seen_tx.clone();
                    move |global| {
                        if global.id == node {
                            let serial = global
                                .props
                                .and_then(|props| props.get(*pw::keys::OBJECT_SERIAL))
                                .and_then(|s| s.parse().ok());
                            if let Some(serial) = serial {
                                let _ = seen.send(Seen::Serial(serial));
                            }
                        }
                    }
                })
                .register();

            let mut props = properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            };
            if let Some(serial) = serial {
                props.insert("target.object", serial.to_string());
            }
            let stream =
                StreamRc::new(core.clone(), "pipewire-stream-test", props).expect("stream");
            let _listener = stream
                .add_local_listener_with_user_data(())
                .process({
                    let seen = seen_tx.clone();
                    move |stream, _| {
                        let Some(mut buffer) = stream.dequeue_buffer() else {
                            return;
                        };
                        let datas = buffer.datas_mut();
                        let Some(data) = datas.first_mut() else {
                            return;
                        };
                        let (size, stride) = (data.chunk().size(), data.chunk().stride());
                        let Some(bytes) = data.data() else {
                            return;
                        };
                        if size == 0 || stride <= 0 {
                            return;
                        }
                        let at = 7 * stride as usize + 5 * 4;
                        if let Some(pixel) = bytes.get(at..at + 4) {
                            let _ = seen.send(Seen::Frame {
                                counter: bytes[0],
                                pixel: [pixel[0], pixel[1], pixel[2], pixel[3]],
                                rows: size / stride as u32,
                            });
                        }
                    }
                })
                .register()
                .expect("listener");

            let wanted = serialize(Object {
                type_: SpaTypes::ObjectParamFormat.as_raw(),
                id: ParamType::EnumFormat.as_raw(),
                properties: vec![
                    Property::new(
                        FormatProperties::MediaType.as_raw(),
                        Value::Id(Id(MediaType::Video.as_raw())),
                    ),
                    Property::new(
                        FormatProperties::MediaSubtype.as_raw(),
                        Value::Id(Id(MediaSubtype::Raw.as_raw())),
                    ),
                    Property::new(
                        FormatProperties::VideoFormat.as_raw(),
                        Value::Choice(ChoiceValue::Id(Choice(
                            ChoiceFlags::empty(),
                            ChoiceEnum::Enum {
                                default: Id(VideoFormat::BGRx.as_raw()),
                                alternatives: vec![
                                    Id(VideoFormat::BGRx.as_raw()),
                                    Id(VideoFormat::BGRA.as_raw()),
                                ],
                            },
                        ))),
                    ),
                ],
            })
            .expect("format");
            let mut params = [Pod::from_bytes(&wanted).expect("pod")];
            let target = serial.is_none().then_some(node);
            stream
                .connect(
                    Direction::Input,
                    target,
                    StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
                    &mut params,
                )
                .expect("connect");

            let _quit = quit_rx.attach(mainloop.loop_(), {
                let mainloop = mainloop.clone();
                move |()| mainloop.quit()
            });
            mainloop.run();
        });
        (seen_rx, quit_tx, thread)
    }

    /// Starts a node on `source` with a fresh name, `on_end` reasons arriving on the receiver.
    fn start_test_node(source: Pattern, max_fps: u32) -> (Producer, mpsc::Receiver<String>) {
        static NODES: AtomicUsize = AtomicUsize::new(0);
        let (ended_tx, ended_rx) = mpsc::channel();
        let producer = Producer::start(
            Spec {
                name: format!(
                    "xdg-desktop-portal-gpui-test-{}-{}",
                    std::process::id(),
                    NODES.fetch_add(1, Ordering::Relaxed)
                ),
                max_fps,
            },
            Box::new(source),
            Box::new(move |reason| {
                let _ = ended_tx.send(reason);
            }),
        )
        .expect("start");
        (producer, ended_rx)
    }

    /// A frame as the consumer saw it: counter, pixel (5, 7), rows.
    type Shot = (u8, [u8; 4], u32);

    /// Reads from the consumer until `wanted` frames arrived or the time is up; returns the
    /// frames' (counter, pixel, rows) and the serial the registry reported.
    fn collect(
        seen: &mpsc::Receiver<Seen>,
        wanted: usize,
        within: Duration,
    ) -> (Vec<Shot>, Option<u64>) {
        let deadline = Instant::now() + within;
        let (mut frames, mut serial) = (Vec::new(), None);
        while frames.len() < wanted && Instant::now() < deadline {
            match seen.recv_timeout(Duration::from_millis(200)) {
                Ok(Seen::Serial(s)) => serial = Some(s),
                Ok(Seen::Frame {
                    counter,
                    pixel,
                    rows,
                }) => frames.push((counter, pixel, rows)),
                Err(_) => {}
            }
        }
        (frames, serial)
    }

    /// Needs a running PipeWire. Starts a node on a synthetic source, checks its id and serial
    /// against the registry, then reads frames from it through a second client.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn a_live_node_delivers_frames() {
        let (producer, ended) = start_test_node(Pattern::new(), 30);
        assert_ne!(producer.node_id(), 0);
        assert_eq!(producer.size(), (320, 180));

        let (seen, quit, consumer) = consume(producer.node_id(), producer.serial());
        let (frames, registry_serial) = collect(&seen, 15, Duration::from_secs(10));
        let _ = quit.send(());
        let _ = consumer.join();

        assert!(frames.len() >= 15, "only {} frames arrived", frames.len());
        for (counter, pixel, rows) in &frames {
            assert_eq!(&pixel[1..], &[5, 7, 255], "pixel (5, 7) of the pattern");
            assert_eq!(pixel[0], *counter);
            assert_eq!(*rows, 180);
        }
        assert!(
            frames.windows(2).all(|w| w[1].0 != w[0].0),
            "a frame was delivered twice"
        );
        assert!(producer.serial().is_some());
        assert_eq!(
            producer.serial(),
            registry_serial,
            "serial from the registry"
        );

        drop(producer);
        assert!(
            ended.try_recv().is_err(),
            "on_end must not run for a dropped producer"
        );
    }

    /// Bottom-up frames reach the consumer top-down.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn a_live_node_flips_bottom_up_frames() {
        let mut source = Pattern::new();
        source.y_invert = true;
        let (producer, _ended) = start_test_node(source, 0);
        let (seen, quit, consumer) = consume(producer.node_id(), producer.serial());
        let (frames, _) = collect(&seen, 5, Duration::from_secs(10));
        let _ = quit.send(());
        let _ = consumer.join();
        assert!(frames.len() >= 5, "only {} frames arrived", frames.len());
        // Row 7 of the picture holds y = 7 although the source stored it near the bottom.
        assert!(frames.iter().all(|(_, pixel, _)| pixel[2] == 7));
    }

    /// Nothing is captured while no consumer streams, and capturing stops again when the
    /// consumer leaves.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn a_live_node_captures_only_for_a_consumer() {
        let source = Pattern::new();
        let calls = source.calls.clone();
        let (producer, _ended) = start_test_node(source, 0);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "captured without a consumer"
        );

        let (seen, quit, consumer) = consume(producer.node_id(), producer.serial());
        let (frames, _) = collect(&seen, 5, Duration::from_secs(10));
        assert!(frames.len() >= 5, "only {} frames arrived", frames.len());
        let _ = quit.send(());
        let _ = consumer.join();

        thread::sleep(Duration::from_millis(300));
        let settled = calls.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            settled,
            "kept capturing after the consumer left"
        );
    }

    /// The frame rate cap spaces the captures out.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn a_live_node_honours_the_frame_rate_cap() {
        let source = Pattern::new();
        let calls = source.calls.clone();
        let (producer, _ended) = start_test_node(source, 5);
        let (seen, quit, consumer) = consume(producer.node_id(), producer.serial());
        let (frames, _) = collect(&seen, 1, Duration::from_secs(10));
        assert_eq!(frames.len(), 1);
        let before = calls.load(Ordering::Relaxed);
        thread::sleep(Duration::from_secs(1));
        let captured = calls.load(Ordering::Relaxed) - before;
        let _ = quit.send(());
        let _ = consumer.join();
        drop(producer);
        // 5 fps for a second is 5 frames; the sources's own 20 ms delay would allow 50.
        assert!(
            (3..=7).contains(&captured),
            "{captured} captures in a second"
        );
    }

    /// A source that grows renegotiates the format and keeps delivering.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn a_live_node_follows_a_resized_source() {
        let mut source = Pattern::new();
        source.grow = Some((10, (400, 220)));
        let (producer, ended) = start_test_node(source, 0);
        let (seen, quit, consumer) = consume(producer.node_id(), producer.serial());
        let (frames, _) = collect(&seen, 60, Duration::from_secs(10));
        let _ = quit.send(());
        let _ = consumer.join();
        let first = frames.iter().position(|(_, _, rows)| *rows == 180);
        let last = frames.iter().rposition(|(_, _, rows)| *rows == 220);
        assert!(
            first.is_some() && last.is_some() && first < last,
            "rows seen: {:?}",
            frames.iter().map(|f| f.2).collect::<Vec<_>>()
        );
        for (_, pixel, _) in &frames {
            assert_eq!(&pixel[1..], &[5, 7, 255]);
        }
        assert_eq!(producer.size(), (400, 220));
        assert!(ended.try_recv().is_err());
    }

    /// Dropping the producer wakes a source blocked waiting for damage and releases it.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn dropping_a_producer_releases_a_blocked_source() {
        struct Still {
            served: bool,
            wake: mpsc::Receiver<()>,
            interrupt: mpsc::Sender<()>,
            released: Arc<AtomicUsize>,
        }
        impl Drop for Still {
            fn drop(&mut self) {
                self.released.fetch_add(1, Ordering::Relaxed);
            }
        }
        impl FrameSource for Still {
            fn size(&self) -> (u32, u32) {
                (64, 64)
            }
            fn format(&self) -> Format {
                Format::Argb8888
            }
            fn next_frame(&mut self, dst: &mut [u8], _stride: usize) -> io::Result<FrameInfo> {
                if !self.served {
                    self.served = true;
                    dst.fill(0x80);
                    return Ok(FrameInfo {
                        width: 64,
                        height: 64,
                        transform: Transform::Normal,
                        y_invert: false,
                    });
                }
                // A still picture: no frame until the interrupt arrives.
                let _ = self.wake.recv();
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn interrupter(&self) -> Option<Interrupter> {
                let interrupt = self.interrupt.clone();
                Some(Box::new(move || {
                    let _ = interrupt.send(());
                }))
            }
        }

        let released = Arc::new(AtomicUsize::new(0));
        let (interrupt, wake) = mpsc::channel();
        let (ended_tx, ended_rx) = mpsc::channel::<String>();
        let producer = Producer::start(
            Spec {
                name: "xdg-desktop-portal-gpui-test-still".into(),
                max_fps: 0,
            },
            Box::new(Still {
                served: false,
                wake,
                interrupt,
                released: released.clone(),
            }),
            Box::new(move |reason| {
                let _ = ended_tx.send(reason);
            }),
        )
        .expect("start");
        let (seen, quit, consumer) = consume(producer.node_id(), producer.serial());
        let (frames, _) = collect(&seen, 1, Duration::from_secs(10));
        assert_eq!(frames.len(), 1, "the first frame arrives");
        // The capture thread is now blocked inside next_frame.
        thread::sleep(Duration::from_millis(200));
        let _ = quit.send(());
        let _ = consumer.join();

        let started = Instant::now();
        drop(producer);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            released.load(Ordering::Relaxed),
            1,
            "the source was dropped"
        );
        assert!(
            ended_rx.try_recv().is_err(),
            "a dropped producer stays silent"
        );
    }

    /// A source that dies ends the stream by itself, exactly once.
    #[test]
    #[ignore = "needs a running PipeWire daemon"]
    fn a_live_source_that_goes_away_ends_the_stream() {
        struct Mortal(Pattern, u32);
        impl FrameSource for Mortal {
            fn size(&self) -> (u32, u32) {
                self.0.size()
            }
            fn format(&self) -> Format {
                self.0.format()
            }
            fn next_frame(&mut self, dst: &mut [u8], stride: usize) -> io::Result<FrameInfo> {
                if self.1 == 0 {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.1 -= 1;
                self.0.next_frame(dst, stride)
            }
        }

        let (ended_tx, ended_rx) = mpsc::channel();
        let producer = Producer::start(
            Spec {
                name: "xdg-desktop-portal-gpui-test-mortal".into(),
                max_fps: 0,
            },
            Box::new(Mortal(Pattern::new(), 3)),
            Box::new(move |reason| {
                let _ = ended_tx.send(reason);
            }),
        )
        .expect("start");
        let (seen, quit, consumer) = consume(producer.node_id(), producer.serial());
        let reason = ended_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("on_end runs");
        assert!(reason.contains("gone"), "{reason}");
        assert!(ended_rx.recv_timeout(Duration::from_millis(500)).is_err());
        drop(seen);
        let _ = quit.send(());
        let _ = consumer.join();
        drop(producer);
    }

    /// Says its buffer is too small `refusals` times, growing each time if `grows`, and is
    /// then gone.
    struct Refusing {
        width: u32,
        refusals: u32,
        grows: bool,
    }

    impl FrameSource for Refusing {
        fn size(&self) -> (u32, u32) {
            (self.width, 16)
        }

        fn format(&self) -> Format {
            Format::Xrgb8888
        }

        fn next_frame(&mut self, _dst: &mut [u8], _stride: usize) -> io::Result<FrameInfo> {
            if self.refusals == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.refusals -= 1;
            self.width += u32::from(self.grows);
            Err(io::ErrorKind::InvalidInput.into())
        }
    }

    /// Runs the capture thread's loop over `source` and returns why it ended.
    fn end_reason(source: Refusing) -> String {
        let shared = Arc::new(Shared::new(source.width, 16, 0));
        shared.set_streaming(true);
        let (to_loop, _from_capture) = pw::channel::channel::<Msg>();
        let (ended_tx, ended_rx) = mpsc::channel();
        let ender = Arc::new(Ender::new(Box::new(move |reason| {
            let _ = ended_tx.send(reason);
        })));
        capture_loop(Box::new(source), shared, to_loop, ender);
        ended_rx.try_recv().expect("the loop ended the stream")
    }

    #[test]
    fn only_refusals_without_a_resize_count_against_a_source() {
        let refusing = |grows| Refusing {
            width: 16,
            refusals: MAX_RESIZE_RETRIES + 3,
            grows,
        };
        assert_eq!(end_reason(refusing(true)), "the captured source is gone");
        let stuck = end_reason(refusing(false));
        assert!(stuck.starts_with("capture failed"), "{stuck}");
    }
}
