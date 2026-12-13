//! Idle inhibition on the Wayland session, for compositors whose idle daemon ignores both
//! `org.freedesktop.ScreenSaver` and logind's `idle` lock (swayidle on sway, hypridle's own
//! listeners, river and labwc setups, ...). Those daemons honour `zwp_idle_inhibit_manager_v1`
//! only.
//!
//! An idle inhibitor needs a surface the compositor shows, so the process owns one invisible
//! one: a 1×1 `zwlr_layer_shell_v1` surface on the overlay layer with a fully transparent
//! buffer, an empty input region, no keyboard interactivity and an exclusive zone of -1, so it
//! takes no space and no input and nothing can be seen of it. It lives on a Wayland
//! connection of its own (not GPUI's) with one worker thread that is started by the first
//! [`acquire`] and then runs for the rest of the process.
//!
//! # Holding
//!
//! Every [`acquire`] returns a [`Lease`]; dropping it releases. The leases are counted
//! ([`RefCount`]): the first one creates the surface and the single inhibitor, the last one to
//! go destroys both. The surface is torn down with the inhibitor rather than kept mapped, so
//! an idle process leaves nothing on the compositor's scene, and a surface the compositor
//! closed in the meantime (its output went away) is replaced by the next acquisition instead of
//! lingering as a dead handle.
//!
//! [`acquire`] blocks on Wayland round trips, so call it through [`crate::bridge::unblock`];
//! dropping a lease never blocks (it takes the state lock only to queue a command). A compositor without `zwlr_layer_shell_v1` or
//! `zwp_idle_inhibit_manager_v1` (or no Wayland session at all) makes [`acquire`] fail, and the
//! failure is remembered: callers keep only the logind lock.

use std::{
    fs::File,
    os::fd::AsFd,
    sync::{
        Mutex, MutexGuard,
        mpsc::{self, Sender},
    },
};

use nix::sys::memfd::{MFdFlags, memfd_create};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_registry::WlRegistry,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

/// What the compositor showed of the invisible surface and the inhibitor behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// The compositor answered the layer surface with a `configure` that was acknowledged.
    pub configured: bool,
    /// The `zwp_idle_inhibitor_v1` object exists on the surface.
    pub inhibitor: bool,
}

/// How a change of the lease count affects the inhibitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The first lease: create the inhibitor.
    Start,
    /// The last lease went: destroy the inhibitor.
    Stop,
    /// Nothing changes.
    Hold,
}

/// Counts the leases that keep the inhibitor alive.
#[derive(Debug, Default)]
pub struct RefCount(usize);

impl RefCount {
    /// Counts one more lease.
    pub fn acquire(&mut self) -> Step {
        self.0 += 1;
        if self.0 == 1 { Step::Start } else { Step::Hold }
    }

    /// Counts one lease less. Releasing more than was acquired changes nothing.
    pub fn release(&mut self) -> Step {
        match self.0 {
            0 => Step::Hold,
            1 => {
                self.0 = 0;
                Step::Stop
            }
            _ => {
                self.0 -= 1;
                Step::Hold
            }
        }
    }
}

/// Messages to the worker thread.
enum Command {
    /// Creates the surface and the inhibitor, and answers once the compositor has seen them.
    Raise(Sender<Result<Report, String>>),
    /// Destroys the inhibitor and the surface.
    Lower,
}

/// The process-wide state.
struct Hub {
    /// The worker, started on first use; the error is why it cannot be.
    worker: Option<Result<Sender<Command>, String>>,
    count: RefCount,
    report: Option<Report>,
}

static HUB: Mutex<Hub> = Mutex::new(Hub {
    worker: None,
    count: RefCount(0),
    report: None,
});

fn hub() -> MutexGuard<'static, Hub> {
    HUB.lock().unwrap_or_else(|e| e.into_inner())
}

/// One holder of the idle inhibitor; the inhibitor lasts while any lease does.
#[derive(Debug)]
pub struct Lease(());

impl Drop for Lease {
    fn drop(&mut self) {
        let mut hub = hub();
        if hub.count.release() != Step::Stop {
            return;
        }
        hub.report = None;
        if let Some(Ok(worker)) = &hub.worker {
            // A worker that is gone took the Wayland connection and the inhibitor with it.
            let _ = worker.send(Command::Lower);
        }
    }
}

/// Serialises acquirers, so a second one never returns while the first is still waiting for
/// the compositor. Releases never take it: they only need [`HUB`], briefly.
static ACQUIRING: Mutex<()> = Mutex::new(());

/// Takes the idle inhibitor, creating it for the first holder. Blocks on Wayland round trips.
pub fn acquire() -> Result<Lease, String> {
    let _turn = ACQUIRING.lock().unwrap_or_else(|e| e.into_inner());
    let gone = || "the idle inhibit thread is gone".to_owned();
    let answer = {
        // Held only to queue the command; the wait below is outside it.
        let mut hub = hub();
        let worker = match hub.worker.get_or_insert_with(spawn) {
            Ok(worker) => worker.clone(),
            Err(e) => return Err(e.clone()),
        };
        if hub.count.acquire() != Step::Start {
            return Ok(Lease(()));
        }
        let (reply, answer) = mpsc::channel();
        if worker.send(Command::Raise(reply)).is_err() {
            hub.count.release();
            return Err(gone());
        }
        answer
    };
    match answer.recv().map_err(|_| gone()).and_then(|r| r) {
        Ok(report) => {
            log::debug!(
                "idle inhibitor raised (surface configured: {}, inhibitor: {})",
                report.configured,
                report.inhibitor
            );
            hub().report = Some(report);
            Ok(Lease(()))
        }
        Err(e) => {
            hub().count.release();
            Err(e)
        }
    }
}

/// Starts the worker and waits until it is connected and has found what it needs.
fn spawn() -> Result<Sender<Command>, String> {
    let (commands, inbox) = mpsc::channel();
    let (ready, started) = mpsc::channel();
    std::thread::Builder::new()
        .name("idle-inhibit".into())
        .spawn(move || match connect() {
            Ok((mut wl, mut queue, globals)) => {
                let _ = ready.send(Ok(()));
                serve(&mut wl, &mut queue, &globals, inbox);
            }
            Err(e) => {
                let _ = ready.send(Err(e));
            }
        })
        .map_err(|e| format!("cannot start the idle inhibit thread: {e}"))?;
    started
        .recv()
        .map_err(|_| "the idle inhibit thread died".to_owned())??;
    Ok(commands)
}

/// What the worker needs from the compositor.
struct Globals {
    compositor: WlCompositor,
    shm: WlShm,
    shell: ZwlrLayerShellV1,
    manager: ZwpIdleInhibitManagerV1,
}

/// The connection's event state.
#[derive(Default)]
struct Wl {
    configured: bool,
    closed: bool,
}

fn connect() -> Result<(Wl, EventQueue<Wl>, Globals), String> {
    let connection = Connection::connect_to_env().map_err(|e| format!("cannot connect: {e}"))?;
    let (list, queue) = registry_queue_init::<Wl>(&connection)
        .map_err(|e| format!("cannot list the globals: {e}"))?;
    let qh = queue.handle();
    let globals = Globals {
        compositor: bind(&list, &qh, 1..=4, "wl_compositor")?,
        shm: bind(&list, &qh, 1..=1, "wl_shm")?,
        shell: bind(&list, &qh, 1..=4, "zwlr_layer_shell_v1")?,
        manager: bind(&list, &qh, 1..=1, "zwp_idle_inhibit_manager_v1")?,
    };
    Ok((Wl::default(), queue, globals))
}

fn bind<I>(
    list: &GlobalList,
    qh: &QueueHandle<Wl>,
    versions: std::ops::RangeInclusive<u32>,
    name: &str,
) -> Result<I, String>
where
    I: Proxy + 'static,
    Wl: Dispatch<I, ()>,
{
    list.bind(qh, versions, ())
        .map_err(|e| format!("the compositor has no {name}: {e}"))
}

/// The objects that make up a raised inhibitor.
struct Raised {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    buffer: WlBuffer,
    inhibitor: ZwpIdleInhibitorV1,
}

impl Raised {
    fn destroy(self) {
        self.inhibitor.destroy();
        self.buffer.destroy();
        self.layer.destroy();
        self.surface.destroy();
    }
}

/// How often the worker looks for events while an inhibitor is raised.
const WATCH: std::time::Duration = std::time::Duration::from_secs(2);

/// Runs commands until the process ends. While leases are held it also notices a layer surface
/// the compositor closed (its output went away) and raises a new one.
fn serve(
    wl: &mut Wl,
    queue: &mut EventQueue<Wl>,
    globals: &Globals,
    inbox: mpsc::Receiver<Command>,
) {
    let mut raised: Option<Raised> = None;
    let mut wanted = false;
    loop {
        let command = if wanted {
            match inbox.recv_timeout(WATCH) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match inbox.recv() {
                Ok(command) => Some(command),
                Err(_) => return,
            }
        };
        match command {
            Some(Command::Raise(reply)) => {
                if let Some(old) = raised.take() {
                    old.destroy();
                }
                let result = raise(wl, queue, globals);
                wanted = result.is_ok();
                let _ = reply.send(match result {
                    Ok((made, report)) => {
                        raised = Some(made);
                        Ok(report)
                    }
                    Err(e) => Err(e),
                });
            }
            Some(Command::Lower) => {
                wanted = false;
                if let Some(old) = raised.take() {
                    old.destroy();
                    if let Err(e) = queue.roundtrip(wl) {
                        log::warn!("the compositor stopped answering idle inhibit: {e}");
                    }
                }
            }
            None => {
                if raised.is_some() {
                    if let Err(e) = queue.roundtrip(wl) {
                        log::warn!("the compositor stopped answering idle inhibit: {e}");
                        continue;
                    }
                    if !wl.closed {
                        continue;
                    }
                    if let Some(old) = raised.take() {
                        old.destroy();
                    }
                }
                // Closed by the compositor, or a re-raise that failed earlier: try again.
                match raise(wl, queue, globals) {
                    Ok((made, _)) => {
                        log::debug!("idle inhibitor raised again");
                        raised = Some(made);
                    }
                    Err(e) => log::debug!("cannot raise the idle inhibitor again: {e}"),
                }
            }
        }
    }
}

fn raise(
    wl: &mut Wl,
    queue: &mut EventQueue<Wl>,
    globals: &Globals,
) -> Result<(Raised, Report), String> {
    let qh = queue.handle();
    let fail = |what: &str, e: &dyn std::fmt::Display| format!("{what}: {e}");
    wl.configured = false;
    wl.closed = false;

    let surface = globals.compositor.create_surface(&qh, ());
    // An empty input region: the surface never takes a click.
    let region = globals.compositor.create_region(&qh, ());
    surface.set_input_region(Some(&region));
    region.destroy();
    let layer = globals.shell.get_layer_surface(
        &surface,
        None,
        Layer::Overlay,
        "xdg-desktop-portal-gpui-idle-inhibit".into(),
        &qh,
        (),
    );
    layer.set_size(1, 1);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    surface.commit();

    // The compositor sends `configure` after the first commit; the surface is mapped once the
    // answer has been acknowledged and a buffer attached.
    for _ in 0..4 {
        if wl.configured || wl.closed {
            break;
        }
        queue
            .roundtrip(wl)
            .map_err(|e| fail("the compositor stopped answering", &e))?;
    }
    if !wl.configured {
        layer.destroy();
        surface.destroy();
        return Err("the compositor did not configure the idle inhibit surface".into());
    }

    let buffer = match transparent_buffer(&globals.shm, &qh) {
        Ok(buffer) => buffer,
        Err(e) => {
            layer.destroy();
            surface.destroy();
            return Err(fail("no shm buffer", &e));
        }
    };
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    let inhibitor = globals.manager.create_inhibitor(&surface, &qh, ());
    queue
        .roundtrip(wl)
        .map_err(|e| fail("the compositor stopped answering", &e))?;
    let report = Report {
        configured: wl.configured,
        inhibitor: inhibitor.is_alive(),
    };
    Ok((
        Raised {
            surface,
            layer,
            buffer,
            inhibitor,
        },
        report,
    ))
}

/// A 1×1 ARGB buffer of zeros: fully transparent.
fn transparent_buffer(shm: &WlShm, qh: &QueueHandle<Wl>) -> std::io::Result<WlBuffer> {
    let file = File::from(memfd_create(c"xdpg-idle-inhibit", MFdFlags::MFD_CLOEXEC)?);
    file.set_len(4)?;
    let pool = shm.create_pool(file.as_fd(), 4, qh, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Ok(buffer)
}

impl Dispatch<WlRegistry, GlobalListContents> for Wl {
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

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Wl {
    fn event(
        wl: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                wl.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {
                log::debug!("the compositor closed the idle inhibit surface");
                wl.closed = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(Wl: ignore WlSurface);
delegate_noop!(Wl: ignore WlShm);
delegate_noop!(Wl: ignore WlBuffer);
delegate_noop!(Wl: WlCompositor);
delegate_noop!(Wl: WlShmPool);
delegate_noop!(Wl: wayland_client::protocol::wl_region::WlRegion);
delegate_noop!(Wl: ZwlrLayerShellV1);
delegate_noop!(Wl: ZwpIdleInhibitManagerV1);
delegate_noop!(Wl: ZwpIdleInhibitorV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_lease_starts_and_last_stops() {
        let mut count = RefCount::default();
        assert_eq!(count.acquire(), Step::Start);
        assert_eq!(count.acquire(), Step::Hold);
        assert_eq!(count.acquire(), Step::Hold);
        assert_eq!(count.release(), Step::Hold);
        assert_eq!(count.release(), Step::Hold);
        assert_eq!(count.release(), Step::Stop);
    }

    #[test]
    fn restarts_after_everything_was_released() {
        let mut count = RefCount::default();
        assert_eq!(count.acquire(), Step::Start);
        assert_eq!(count.release(), Step::Stop);
        assert_eq!(count.acquire(), Step::Start);
    }

    #[test]
    fn over_release_does_not_underflow() {
        let mut count = RefCount::default();
        assert_eq!(count.release(), Step::Hold);
        assert_eq!(count.acquire(), Step::Start);
        assert_eq!(count.release(), Step::Stop);
        assert_eq!(count.release(), Step::Hold);
        assert_eq!(count.acquire(), Step::Start);
    }

    /// Needs a Wayland session with `zwlr_layer_shell_v1` and `zwp_idle_inhibit_manager_v1`
    /// (niri, sway, Hyprland): `cargo test -- --ignored idle_inhibit`.
    #[test]
    #[ignore = "needs a live Wayland compositor"]
    fn live_inhibitor_is_configured_and_released() {
        let first = acquire().expect("the compositor supports idle inhibition");
        let raised = Report {
            configured: true,
            inhibitor: true,
        };
        assert_eq!(hub().report, Some(raised));
        // A second holder shares the same inhibitor.
        let second = acquire().expect("a second lease");
        assert_eq!(hub().report, Some(raised));
        drop(first);
        assert!(
            hub().report.is_some(),
            "one lease still holds the inhibitor"
        );
        drop(second);
        assert!(hub().report.is_none(), "the last release lowers it");
        // And it can be raised again.
        let _again = acquire().expect("raised again");
        assert_eq!(hub().report, Some(raised));
    }
}
