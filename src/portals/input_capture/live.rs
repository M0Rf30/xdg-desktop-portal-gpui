//! A live check of the whole portal, over D-Bus, against a compositor: the tests here are
//! `#[ignore]`d because they need one.
//!
//! The setup, all in one private environment so that nothing of the user's is touched:
//!
//! - a headless sway (`WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
//!   sway -c <config>`) with a private `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY` and `SWAYSOCK`
//!   exported to everything below, and a 1280×720 `HEADLESS-1`;
//! - a virtual keyboard held open (`wtype x -s 900000`, started after sway: a headless seat
//!   has no keyboard, hence no keymap for the portal to hand to EIS clients);
//! - the portal binary, started inside `dbus-run-session`, and this test in the same session:
//!   `dbus-run-session -- sh -c 'target/debug/xdg-desktop-portal-gpui & sleep 3; cargo test
//!   live_portal -- --ignored --nocapture'`.
//!
//! The test goes through the version 2 flow (`CreateSession2`, `Start` with `persist_mode`),
//! then starts a session with the `restore_data` it got, which must not ask again, and ends
//! with the version 1 `CreateSession`. It answers the consent dialog itself, by sending Enter with `wtype` (and `unshare`)
//! once sway shows the window.

use std::{
    collections::HashMap,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use futures::{StreamExt, executor::block_on};
use reis::event::EiEvent;
use zbus::{Connection, ObjectPath, OwnedFd, OwnedVariant, Proxy, Variant};

use crate::{
    BUS_NAME, OBJECT_PATH,
    input_capture::eis::testing::Client,
    virtual_input::{Devices, Injector},
};

const INTERFACE: &str = "org.freedesktop.impl.portal.InputCapture";
const APP: &str = "org.example.CaptureTest";

type Results = HashMap<String, OwnedVariant>;

/// A signal of the portal: its name and the `options` it carries.
type Signal = (String, Results);

fn path(path: &str) -> ObjectPath<'_> {
    ObjectPath::try_from(path).expect("a valid path")
}

fn sway_shows_the_dialog() -> bool {
    Command::new("swaymsg")
        .args(["-t", "get_tree"])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).contains("\"xdg-desktop-portal-gpui\""))
        .unwrap_or(false)
}

/// Presses Enter in the consent dialog once it is on screen, again every second until
/// `answered` is set: the window does not take keys before its first frame.
///
/// This is `wtype`, not the injector: the seat's keymap is wtype's one-key keymap here, which
/// the injector would translate its evdev codes with. `/tmp` is given a tmpfs of its own for
/// it, since wtype writes its keymap there and a full one makes the compositor refuse it.
fn accept_the_dialog(answered: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !sway_shows_the_dialog() {
            assert!(Instant::now() < deadline, "the dialog never appeared");
            std::thread::sleep(Duration::from_millis(100));
        }
        while !answered.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(1));
            // A first key of a new virtual keyboard can be lost.
            let _ = Command::new("unshare")
                .args([
                    "-rm",
                    "sh",
                    "-c",
                    "mount -t tmpfs none /tmp && wtype -k Shift_L && wtype -k Return",
                ])
                .status();
        }
    })
}

struct Portal {
    proxy: Proxy<'static>,
    /// The session the helpers address.
    session: String,
    signals: mpsc::Receiver<Signal>,
    next_request: u32,
}

impl Portal {
    fn connect() -> Self {
        block_on(async {
            let connection = Connection::session().await.expect("the session bus");
            let proxy = Proxy::new(&connection, BUS_NAME, OBJECT_PATH, INTERFACE)
                .await
                .expect("a proxy");
            let mut stream = proxy.receive_all_signals().await.expect("a signal stream");
            let (tx, signals) = mpsc::channel();
            std::thread::spawn(move || {
                block_on(async move {
                    while let Some(message) = stream.next().await {
                        let Some(member) = message.header().member().map(|m| m.to_string()) else {
                            continue;
                        };
                        let Ok((_, options)) =
                            message.body().deserialize::<(ObjectPath<'_>, Results)>()
                        else {
                            continue;
                        };
                        if tx.send((member, options)).is_err() {
                            break;
                        }
                    }
                });
            });
            Self {
                proxy,
                session: SESSION.into(),
                signals,
                next_request: 0,
            }
        })
    }

    /// Calls `method` and waits for the answer, which may be an error.
    fn try_call<B, R>(&self, method: &'static str, body: &B) -> zbus::Result<R>
    where
        B: serde::ser::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        block_on(self.proxy.call(method, body))
    }

    /// Calls `method` and waits for the answer.
    fn call<B, R>(&self, method: &'static str, body: &B) -> R
    where
        B: serde::ser::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        self.try_call(method, body)
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn request(&mut self) -> String {
        self.next_request += 1;
        format!(
            "/org/freedesktop/portal/desktop/request/test/ic{}",
            self.next_request
        )
    }

    fn signal(&self) -> Signal {
        self.signals
            .recv_timeout(Duration::from_secs(10))
            .expect("the portal emits a signal")
    }

    fn no_signal(&self) {
        assert!(
            self.signals
                .recv_timeout(Duration::from_millis(500))
                .is_err(),
            "no signal expected"
        );
    }
}

fn number(results: &Results, key: &str) -> u32 {
    u32::try_from(
        results
            .get(key)
            .unwrap_or_else(|| panic!("no {key}"))
            .try_clone()
            .expect("a copy"),
    )
    .unwrap_or_else(|e| panic!("{key} is not a u32: {e}"))
}

fn zones_of(results: &Results) -> Vec<(u32, u32, i32, i32)> {
    results["zones"]
        .try_clone()
        .ok()
        .and_then(|v| TryInto::try_into(v).ok())
        .expect("a(uuii)")
}

fn failed_of(results: &Results) -> Vec<u32> {
    results["failed_barriers"]
        .try_clone()
        .ok()
        .and_then(|v| TryInto::try_into(v).ok())
        .expect("au")
}

fn barrier(id: u32, position: (i32, i32, i32, i32)) -> HashMap<&'static str, Variant<'static>> {
    HashMap::from([
        ("barrier_id", Variant::from(id)),
        ("position", Variant::from(position)),
    ])
}

fn none() -> HashMap<&'static str, Variant<'static>> {
    HashMap::new()
}

const SESSION: &str = "/org/freedesktop/portal/desktop/session/test/ic";
const RESTORED: &str = "/org/freedesktop/portal/desktop/session/test/ic_restored";
const LEGACY: &str = "/org/freedesktop/portal/desktop/session/test/ic_legacy";

impl Portal {
    /// `Enable`, `Disable` or `ConnectToEIS`' sibling that answers with a response code.
    fn simple(&self, method: &'static str) -> u32 {
        let (response, _): (u32, Results) = self.call(method, &(path(&self.session), APP, none()));
        response
    }

    fn zones(&mut self) -> (u32, Results) {
        let handle = self.request();
        self.call(
            "GetZones",
            &(path(&handle), path(&self.session), APP, none()),
        )
    }

    /// Sets `barriers` against `zone_set` and returns the ids that were refused.
    fn set_barriers(
        &mut self,
        barriers: Vec<HashMap<&'static str, Variant<'static>>>,
        zone_set: u32,
    ) -> Vec<u32> {
        let handle = self.request();
        let (response, results): (u32, Results) = self.call(
            "SetPointerBarriers",
            &(
                path(&handle),
                path(&self.session),
                APP,
                none(),
                barriers,
                zone_set,
            ),
        );
        assert_eq!(response, 0);
        failed_of(&results)
    }

    /// Closes the session at `path`, as the frontend does.
    fn close(&self, path: &str) {
        let session = Proxy::new(
            self.proxy.connection(),
            BUS_NAME,
            path.to_owned(),
            "org.freedesktop.impl.portal.Session",
        );
        let session = block_on(session).expect("a session proxy");
        block_on(session.call_method("Close", &())).expect("Close");
    }

    /// `Start` with `options`: the response and the results.
    fn start(&mut self, options: HashMap<&'static str, Variant<'static>>) -> (u32, Results) {
        let handle = self.request();
        self.call(
            "Start",
            &(path(&handle), path(&self.session), APP, "", options),
        )
    }

    /// `Release` of the capture `id`, with the response it gets.
    fn release(&self, id: u32) -> u32 {
        let options = HashMap::from([
            ("activation_id", Variant::from(id)),
            ("cursor_position", Variant::from((640.0f64, 360.0f64))),
        ]);
        let (response, _): (u32, Results) =
            self.call("Release", &(path(&self.session), APP, options));
        response
    }
}

#[test]
#[ignore = "needs a headless sway, a virtual keyboard and the portal in a private session"]
fn live_portal_round_trip() {
    let injector = Injector::connect(Devices {
        keyboard: false,
        pointer: true,
    })
    .unwrap_or_else(|e| panic!("{e}"));
    let mut portal = Portal::connect();

    let supported: u32 =
        block_on(portal.proxy.get_property("SupportedCapabilities")).expect("the property");
    assert_eq!(supported, 3, "keyboard and pointer");
    let version: u32 = block_on(portal.proxy.get_property("version")).expect("the property");
    assert_eq!(version, 2);

    // CreateSession2 makes a session with nothing in it: it answers no call but Start and
    // Close, and a Start without capabilities leaves it as it is.
    let created: Results = portal.call("CreateSession2", &(path(SESSION), APP, none()));
    assert!(created.is_empty());
    assert_eq!(portal.zones().0, 2, "GetZones before Start");
    assert_eq!(portal.simple("Enable"), 2, "Enable before Start");
    assert_eq!(portal.simple("Disable"), 2, "Disable before Start");
    assert_eq!(portal.release(1), 2, "Release before Start");
    assert!(
        portal
            .try_call::<_, OwnedFd>("ConnectToEIS", &(path(SESSION), APP, none()))
            .is_err(),
        "ConnectToEIS before Start"
    );
    assert_eq!(portal.start(HashMap::new()).0, 2, "no capabilities");
    assert_eq!(
        portal
            .start(HashMap::from([("capabilities", Variant::from(0u32))]))
            .0,
        2,
        "zero capabilities"
    );

    // Start shows the consent dialog, and hands back what to restore.
    let answered = Arc::new(AtomicBool::new(false));
    let accepted = accept_the_dialog(answered.clone());
    let (response, results) = portal.start(HashMap::from([
        ("capabilities", Variant::from(3u32)),
        ("persist_mode", Variant::from(2u32)),
    ]));
    answered.store(true, Ordering::Relaxed);
    accepted.join().expect("the dialog was accepted");
    assert_eq!(response, 0);
    assert_eq!(number(&results, "capabilities"), 3);
    let clipboard: bool = results["clipboard_enabled"]
        .try_clone()
        .ok()
        .and_then(|v| TryInto::try_into(v).ok())
        .expect("a boolean");
    assert!(!clipboard, "there is no clipboard portal");
    let restore = results["restore_data"].try_clone().expect("restore_data");
    assert_eq!(restore.value_signature().to_string(), "(suv)");
    assert_eq!(portal.start(HashMap::new()).0, 2, "a session starts once");

    // The zones are the one monitor.
    let (response, results) = portal.zones();
    assert_eq!(response, 0);
    assert_eq!(zones_of(&results), [(1280, 720, 0, 0)]);
    let zone_set = number(&results, "zone_set");

    // A stale zone set fails everything; an interior line and a diagonal fail alone.
    assert_eq!(
        portal.set_barriers(vec![barrier(1, (1280, 0, 1280, 719))], zone_set + 5),
        [1]
    );
    let failed = portal.set_barriers(
        vec![
            barrier(1, (1280, 0, 1280, 719)),
            barrier(2, (640, 0, 640, 719)),
            barrier(3, (0, 0, 100, 100)),
        ],
        zone_set,
    );
    assert_eq!(failed, [2, 3]);

    // Enabling needs the EIS connection first.
    assert_eq!(portal.simple("Enable"), 2, "enabled before ConnectToEIS");
    let fd: OwnedFd = portal.call("ConnectToEIS", &(path(SESSION), APP, none()));
    assert!(
        portal
            .try_call::<_, OwnedFd>("ConnectToEIS", &(path(SESSION), APP, none()))
            .is_err(),
        "a session connects once"
    );
    let client = Client::receiver(std::os::fd::OwnedFd::from(fd));
    client.bind_all(2);
    assert_eq!(portal.simple("Enable"), 0);
    portal.no_signal();

    // Crossing the barrier activates the session.
    let goto = |x: f64, y: f64| injector.pointer_motion_absolute(None, x, y, 1280.0, 720.0);
    goto(640.0, 360.0);
    std::thread::sleep(Duration::from_millis(300));
    goto(1279.5, 360.0);
    let (name, options) = portal.signal();
    assert_eq!(name, "Activated");
    let activation = number(&options, "activation_id");
    assert_eq!(number(&options, "barrier_id"), 1);
    let (x, y): (f64, f64) = options["cursor_position"]
        .try_clone()
        .ok()
        .and_then(|v| TryInto::try_into(v).ok())
        .expect("(dd)");
    assert!(
        (x - 1279.5).abs() <= 1.0 && (y - 360.0).abs() <= 1.0,
        "{x} {y}"
    );
    loop {
        if let EiEvent::DeviceStartEmulating(start) = client.next() {
            assert_eq!(start.sequence, activation);
            break;
        }
    }
    injector.pointer_motion(4.0, -2.0);
    loop {
        if let EiEvent::PointerMotion(m) = client.next() {
            assert!((m.dx - 4.0).abs() < 0.01 && (m.dy + 2.0).abs() < 0.01);
            break;
        }
    }

    // A release with an unknown id does nothing; the right one ends the capture, and its
    // return is all the app is told.
    assert_eq!(portal.release(activation + 100), 0);
    portal.no_signal();
    assert_eq!(portal.release(activation), 0);
    loop {
        if let EiEvent::DeviceStopEmulating(_) = client.next() {
            break;
        }
    }
    portal.no_signal();

    // Disable during a capture ends it without a word either.
    std::thread::sleep(Duration::from_millis(500));
    goto(640.0, 360.0);
    std::thread::sleep(Duration::from_millis(300));
    goto(1279.5, 360.0);
    let (name, options) = portal.signal();
    assert_eq!(name, "Activated");
    let second = number(&options, "activation_id");
    assert_ne!(second, activation);
    assert_eq!(portal.simple("Disable"), 0);
    loop {
        if let EiEvent::DeviceStopEmulating(_) = client.next() {
            break;
        }
    }
    portal.no_signal();

    // A change of the monitors, with a capture under way, ends it and disables the session:
    // Deactivated, Disabled, then ZonesChanged naming the zone set that is gone.
    assert_eq!(portal.simple("Enable"), 0);
    std::thread::sleep(Duration::from_millis(500));
    goto(640.0, 360.0);
    std::thread::sleep(Duration::from_millis(300));
    goto(1279.5, 360.0);
    let (name, options) = portal.signal();
    assert_eq!(name, "Activated");
    let third = number(&options, "activation_id");
    let output = Command::new("swaymsg")
        .arg("create_output")
        .output()
        .expect("swaymsg runs");
    assert!(output.status.success(), "{output:?}");
    // Sway drops the pointer lock while it rearranges, which ends the capture; the cursor at
    // the edge must not capture again against zones that are being replaced: the app sees the
    // end of the capture, the session disabled and the zone set gone, once each.
    let (name, options) = portal.signal();
    assert_eq!(name, "Deactivated");
    assert_eq!(number(&options, "activation_id"), third);
    assert_eq!(portal.signal().0, "Disabled");
    let (name, options) = portal.signal();
    assert_eq!(name, "ZonesChanged");
    assert_eq!(number(&options, "zone_set"), zone_set);
    portal.no_signal();
    let (_, results) = portal.zones();
    assert!(number(&results, "zone_set") > zone_set);
    assert_eq!(zones_of(&results).len(), 2, "{results:?}");

    // Closing the session ends it, with nothing announced.
    portal.close(SESSION);
    let (response, _) = portal.zones();
    assert_eq!(response, 2, "the session is gone");
    portal.no_signal();

    // A start with the restore data of the first does not ask: no one answers a dialog here.
    portal.session = RESTORED.into();
    let _: Results = portal.call("CreateSession2", &(path(RESTORED), APP, none()));
    let (response, results) = portal.start(HashMap::from([
        ("capabilities", Variant::from(3u32)),
        ("restore_data", Variant::from(restore)),
    ]));
    assert_eq!(response, 0);
    assert_eq!(number(&results, "capabilities"), 3);
    assert!(!results.contains_key("restore_data"), "nothing to persist");
    assert_eq!(portal.zones().0, 0, "a started session answers");
    assert!(!sway_shows_the_dialog(), "no dialog for a restored session");
    portal.close(RESTORED);

    // The version 1 CreateSession asks and starts in one call.
    portal.session = LEGACY.into();
    let answered = Arc::new(AtomicBool::new(false));
    let accepted = accept_the_dialog(answered.clone());
    let handle = portal.request();
    let (response, results): (u32, Results) = portal.call(
        "CreateSession",
        &(
            path(&handle),
            path(LEGACY),
            APP,
            "",
            HashMap::from([("capabilities", Variant::from(3u32))]),
        ),
    );
    answered.store(true, Ordering::Relaxed);
    accepted.join().expect("the dialog was accepted");
    assert_eq!(response, 0);
    assert_eq!(number(&results, "capabilities"), 3);
    assert_eq!(portal.zones().0, 0, "a version 1 session is started");
    portal.close(LEGACY);
}
