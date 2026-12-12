//! The Hyprland backend: binds made at run time over Hyprland's command socket.
//!
//! `keyword bind` takes a bind like a line of `hyprland.conf` and needs no file. A shortcut is
//! two binds sent in one `[[BATCH]]`: `bind` runs `exec EXE --activate APP SHORTCUT` on the
//! press and `bindr` runs `--deactivate` on the release, so the portal sees real key
//! releases ([`Mode::PressRelease`]). `keyword unbind MODS, KEY` takes both back. The answer
//! to a batch says `ok` for each command and an error text otherwise; anything else refuses
//! the shortcut.
//!
//! Hyprland drops runtime binds when it reloads its config and announces it with a
//! `configreloaded` event on its event socket: [`watch`] reports it and the engine makes the
//! binds again ([`super::runtime`]).
//!
//! Hyprland keeps two binds on one key, and `unbind` removes every bind on it, so the portal
//! looks at `j/binds` first and refuses a key the user's config binds. A bind of its own
//! that a crashed portal left behind is removed before the key is bound again.
//!
//! Application and shortcut ids reach Hyprland's config parser, where `,` separates the
//! fields and `;` the commands of a batch, and then a shell. They are sent hex-encoded when
//! they are not plain ([`super::args`]), and the executable's path must be plain too.

use std::{collections::HashSet, io, path::Path, sync::mpsc, time::Duration};

use futures::channel::mpsc as async_mpsc;
use serde_json::Value;

use super::{
    Bind, args,
    runtime::{self, Binds, Msg, Runtime},
    trigger::Modifiers,
};
use crate::compositor::hyprland as ipc;

/// How long to wait before trying Hyprland's event socket again.
const RECONNECT: Duration = Duration::from_secs(5);

/// What the backend asks of Hyprland; a fake stands in for it in the tests.
pub trait Socket: Send + 'static {
    /// Sends one request on the command socket and returns the answer.
    fn request(&mut self, command: &str) -> io::Result<String>;
}

/// Hyprland's command socket.
pub struct Live;

impl Socket for Live {
    fn request(&mut self, command: &str) -> io::Result<String> {
        ipc::request(command)
    }
}

/// A key as Hyprland tells it apart: the modifier mask and the lowercase key name.
type Key = (u64, String);

/// The binds of one Hyprland.
pub struct Hyprland<S> {
    socket: S,
    /// The path of the executable as the binds spell it; `None` when it cannot be spelled.
    exe: Option<String>,
    /// Keys the user's config binds (not in a submap).
    taken: HashSet<Key>,
    /// Keys that carry a bind of the portal's, from this or an earlier run.
    ours: HashSet<Key>,
}

/// Hyprland's modifier mask bits.
const SHIFT: u64 = 1;
const CTRL: u64 = 4;
const ALT: u64 = 8;
const SUPER: u64 = 64;

fn mask(modifiers: Modifiers) -> u64 {
    [
        (modifiers.shift, SHIFT),
        (modifiers.ctrl, CTRL),
        (modifiers.alt, ALT),
        (modifiers.logo, SUPER),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .fold(0, |mask, (_, bit)| mask | bit)
}

fn key_of(bind: &Bind) -> Key {
    (
        mask(bind.trigger.modifiers),
        bind.trigger.hyprland().1.to_lowercase(),
    )
}

/// Whether Hyprland's answer says every command of the request worked: `ok` once per command,
/// however it separates them.
fn all_ok(answer: &str) -> bool {
    !answer.trim().is_empty() && answer.replace("ok", "").trim().is_empty()
}

/// `keyword bind` or `keyword bindr` of `bind`, running `exe` with `event` (`--activate` or
/// `--deactivate`).
fn bind_line(keyword: &str, exe: &str, event: &str, bind: &Bind) -> String {
    let (mods, key) = bind.trigger.hyprland();
    format!(
        "keyword {keyword} {mods}, {key}, exec, {exe} {event} {} {}",
        args::encode(&bind.app_id),
        args::encode(&bind.shortcut_id),
    )
}

fn unbind_line(bind: &Bind) -> String {
    let (mods, key) = bind.trigger.hyprland();
    format!("keyword unbind {mods}, {key}")
}

/// The request that makes both binds of `bind`: the press and the release.
fn bind_request(exe: &str, bind: &Bind) -> String {
    format!(
        "[[BATCH]]{};{}",
        bind_line("bind", exe, "--activate", bind),
        bind_line("bindr", exe, "--deactivate", bind),
    )
}

/// The keys the binds in `listing` (the answer to `j/binds`) use: those of the user's
/// config, and those that run `exe --activate` or `--deactivate`, which are the portal's.
fn keys(listing: &Value, exe: &str) -> (HashSet<Key>, HashSet<Key>) {
    let (mut taken, mut ours) = (HashSet::new(), HashSet::new());
    for entry in listing.as_array().into_iter().flatten() {
        let Some(key) = entry["key"].as_str().filter(|k| !k.is_empty()) else {
            continue;
        };
        let key = (entry["modmask"].as_u64().unwrap_or(0), key.to_lowercase());
        let arg = entry["arg"].as_str().unwrap_or_default();
        let is_ours = entry["dispatcher"] == "exec"
            && [" --activate ", " --deactivate "]
                .iter()
                .any(|flag| arg.starts_with(&format!("{exe}{flag}")));
        if is_ours {
            ours.insert(key);
        } else if entry["submap"].as_str().unwrap_or_default().is_empty() {
            taken.insert(key);
        }
    }
    (taken, ours)
}

impl<S: Socket> Hyprland<S> {
    pub fn new(socket: S, exe: &Path) -> Self {
        let plain = args::plain_path(exe).map(str::to_owned);
        if plain.is_none() {
            log::warn!(
                "{} has characters that Hyprland's config language could misread: \
                 shortcuts cannot be bound",
                exe.display()
            );
        }
        Self {
            socket,
            exe: plain,
            taken: HashSet::new(),
            ours: HashSet::new(),
        }
    }

    fn request(&mut self, command: &str) -> Result<String, String> {
        self.socket
            .request(command)
            .map_err(|e| format!("cannot reach Hyprland: {e}"))
    }
}

impl<S: Socket> Binds for Hyprland<S> {
    fn prepare(&mut self) {
        let Some(exe) = self.exe.clone() else {
            return;
        };
        let listing = self
            .request("j/binds")
            .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()));
        match listing {
            Ok(listing) => (self.taken, self.ours) = keys(&listing, &exe),
            Err(e) => {
                log::warn!("cannot list Hyprland's binds to avoid its keys: {e}");
                self.taken.clear();
                self.ours.clear();
            }
        }
    }

    fn bind(&mut self, bind: &Bind) -> Result<(), String> {
        let exe = self.exe.clone().ok_or_else(|| {
            "the portal's executable has a path Hyprland's config language cannot carry".to_owned()
        })?;
        let key = key_of(bind);
        if self.taken.contains(&key) {
            let (mods, key) = bind.trigger.hyprland();
            return Err(format!(
                "{mods} {key} is already bound in the Hyprland config"
            ));
        }
        if self.ours.remove(&key) {
            self.request(&unbind_line(bind))?;
        }
        let answer = self.request(&bind_request(&exe, bind))?;
        if all_ok(&answer) {
            Ok(())
        } else {
            self.unbind(bind);
            Err(answer.trim().to_owned())
        }
    }

    fn unbind(&mut self, bind: &Bind) {
        match self.request(&unbind_line(bind)) {
            Ok(answer) if all_ok(&answer) => {}
            Ok(answer) => log::debug!("unbind {}: {}", bind.trigger.xdg(), answer.trim()),
            Err(e) => log::debug!("unbind {}: {e}", bind.trigger.xdg()),
        }
    }
}

/// Whether the event is Hyprland saying it reloaded its config.
fn is_reload(event: &str) -> bool {
    event == "configreloaded"
}

/// Starts the backend: the worker that owns the binds, and the watcher of reloads.
pub fn start(exe: &Path) -> (Runtime, async_mpsc::UnboundedReceiver<Vec<Bind>>) {
    runtime::start(Hyprland::new(Live, exe), watch)
}

/// Follows Hyprland's events on a thread of its own and reports each config reload; after a
/// lost connection it reports one too, since binds may have been lost meanwhile.
fn watch(messages: mpsc::Sender<Msg>) {
    std::thread::spawn(move || {
        let mut first = true;
        loop {
            match follow(&messages, !first) {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => log::debug!("Hyprland's event stream ended: {e}"),
            }
            first = false;
            std::thread::sleep(RECONNECT);
        }
    });
}

/// Reads events until the stream ends. `Ok(false)` when the worker is gone.
fn follow(messages: &mpsc::Sender<Msg>, announce: bool) -> io::Result<bool> {
    let events = ipc::events()?;
    if announce && messages.send(Msg::Reloaded).is_err() {
        return Ok(false);
    }
    for event in events {
        let (event, _) = event?;
        if is_reload(&event) && messages.send(Msg::Reloaded).is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shortcuts::{runtime::Engine, trigger::Trigger};
    use serde_json::json;

    const EXE: &str = "/usr/bin/xdg-desktop-portal-gpui";

    fn bind_of(app: &str, id: &str, trigger: &str) -> Bind {
        Bind {
            app_id: app.into(),
            shortcut_id: id.into(),
            trigger: Trigger::parse(trigger).unwrap(),
        }
    }

    fn bind(id: &str, trigger: &str) -> Bind {
        bind_of("org.example.App", id, trigger)
    }

    #[test]
    fn a_shortcut_is_one_batch_of_a_press_and_a_release_bind() {
        let b = bind("toggle", "LOGO+SHIFT+t");
        assert_eq!(
            bind_request(EXE, &b),
            "[[BATCH]]keyword bind SUPER SHIFT, T, exec, \
             /usr/bin/xdg-desktop-portal-gpui --activate org.example.App toggle;\
             keyword bindr SUPER SHIFT, T, exec, \
             /usr/bin/xdg-desktop-portal-gpui --deactivate org.example.App toggle"
        );
        assert_eq!(unbind_line(&b), "keyword unbind SUPER SHIFT, T");
    }

    #[test]
    fn keys_without_modifiers_and_with_punctuation() {
        assert_eq!(
            bind_line("bind", EXE, "--activate", &bind("m", "XF86AudioMute")),
            "keyword bind , XF86AudioMute, exec, \
             /usr/bin/xdg-desktop-portal-gpui --activate org.example.App m"
        );
        assert_eq!(
            unbind_line(&bind("c", "LOGO+,")),
            "keyword unbind SUPER, comma"
        );
        assert_eq!(
            unbind_line(&bind("c", "CTRL+KP_5")),
            "keyword unbind CTRL, KP_5"
        );
    }

    #[test]
    fn ids_cannot_inject_a_second_command_or_field() {
        let hostile = [
            "x;keyword exec evil",
            "x, exec, evil",
            "x\nkeyword exec evil",
            "x' ; evil",
            "x\" ; evil",
            "$(evil)",
            "x#y",
            "x\\",
        ];
        for id in hostile {
            let request = bind_request(EXE, &bind_of(id, id, "LOGO+a"));
            // The batch separator, the field separator and nothing else: two commands of
            // five comma-separated fields at most.
            assert_eq!(request.matches(';').count(), 1, "{request:?}");
            assert_eq!(request.lines().count(), 1, "{request:?}");
            for line in request["[[BATCH]]".len()..].split(';') {
                assert_eq!(line.matches(',').count(), 3, "{line:?}");
                for forbidden in ['\'', '"', '\\', '$', '#', '`'] {
                    assert!(!line.contains(forbidden), "{forbidden:?} in {line:?}");
                }
            }
        }
    }

    #[test]
    fn answers_are_ok_only_when_every_command_was() {
        assert!(all_ok("ok"));
        assert!(all_ok("ok\n"));
        assert!(all_ok("ok\n\nok"));
        assert!(all_ok("okok"));
        assert!(!all_ok(""));
        assert!(!all_ok("ok\n\nInvalid dispatcher"));
        assert!(!all_ok("bind: invalid key"));
    }

    #[test]
    fn modifier_masks_follow_hyprland() {
        assert_eq!(key_of(&bind("a", "LOGO+SHIFT+a")), (65, "a".into()));
        assert_eq!(key_of(&bind("a", "CTRL+ALT+Return")), (12, "return".into()));
        assert_eq!(key_of(&bind("a", "F5")), (0, "f5".into()));
    }

    #[test]
    fn the_listing_separates_the_users_binds_from_ours() {
        let listing = json!([
            {"modmask": 64, "submap": "", "key": "Q", "dispatcher": "killactive", "arg": ""},
            {"modmask": 64, "submap": "", "key": "T", "dispatcher": "exec",
             "arg": "/usr/bin/xdg-desktop-portal-gpui --activate a b"},
            {"modmask": 4, "submap": "", "key": "R", "dispatcher": "exec",
             "arg": "/usr/bin/xdg-desktop-portal-gpui --deactivate a b"},
            {"modmask": 0, "submap": "resize", "key": "Left", "dispatcher": "resizeactive", "arg": "-10 0"},
            {"modmask": 64, "submap": "", "key": "", "keycode": 10, "dispatcher": "workspace", "arg": "1"},
            // Someone else's use of the same binary is not ours.
            {"modmask": 8, "submap": "", "key": "X", "dispatcher": "exec", "arg": "/usr/bin/other --activate"},
        ]);
        let (taken, ours) = keys(&listing, EXE);
        assert_eq!(
            taken,
            HashSet::from([(64, "q".to_owned()), (8, "x".to_owned())])
        );
        assert_eq!(
            ours,
            HashSet::from([(64, "t".to_owned()), (4, "r".to_owned())])
        );
    }

    /// A Hyprland with a `j/binds` listing, a list of requests it got, and keys it refuses.
    struct Fake {
        listing: String,
        requests: Vec<String>,
        refuses: Vec<&'static str>,
    }

    impl Fake {
        fn new(listing: Value) -> Self {
            Self {
                listing: listing.to_string(),
                requests: Vec::new(),
                refuses: Vec::new(),
            }
        }
    }

    impl Socket for Fake {
        fn request(&mut self, command: &str) -> io::Result<String> {
            self.requests.push(command.to_owned());
            if command == "j/binds" {
                return Ok(self.listing.clone());
            }
            if self.refuses.iter().any(|k| command.contains(k)) {
                return Ok("ok\n\nInvalid key".into());
            }
            Ok(if command.starts_with("[[BATCH]]") {
                "ok\n\nok".into()
            } else {
                "ok".into()
            })
        }
    }

    fn engine(fake: Fake) -> Engine<Hyprland<Fake>> {
        Engine::new(Hyprland::new(fake, Path::new(EXE)))
    }

    fn requests(engine: &mut Engine<Hyprland<Fake>>) -> Vec<String> {
        std::mem::take(&mut engine.binds_mut().socket.requests)
            .into_iter()
            .filter(|r| r != "j/binds")
            .collect()
    }

    #[test]
    fn a_refused_bind_is_reported_and_removed() {
        let mut fake = Fake::new(json!([]));
        fake.refuses.push("Nokey");
        let mut engine = engine(fake);
        let refused = engine.set(vec![bind("ok", "LOGO+a"), bind("bad", "LOGO+Nokey")]);
        assert_eq!(refused, [bind("bad", "LOGO+Nokey")]);
        let sent = requests(&mut engine);
        assert_eq!(sent.len(), 3);
        assert!(sent[0].starts_with("[[BATCH]]keyword bind SUPER, A,"));
        assert!(sent[1].starts_with("[[BATCH]]keyword bind SUPER, Nokey,"));
        // What the failed batch may have left is taken back.
        assert_eq!(sent[2], "keyword unbind SUPER, Nokey");
    }

    #[test]
    fn the_users_own_keys_are_never_taken() {
        let listing = json!([
            {"modmask": 64, "submap": "", "key": "RETURN", "dispatcher": "exec", "arg": "foot"},
        ]);
        let mut engine = engine(Fake::new(listing));
        let refused = engine.set(vec![bind("term", "LOGO+Return"), bind("free", "LOGO+F9")]);
        assert_eq!(refused, [bind("term", "LOGO+Return")]);
        let sent = requests(&mut engine);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("SUPER, F9"));
    }

    #[test]
    fn a_bind_a_crashed_portal_left_is_replaced_not_doubled() {
        let listing = json!([
            {"modmask": 64, "submap": "", "key": "A", "dispatcher": "exec",
             "arg": "/usr/bin/xdg-desktop-portal-gpui --activate old id"},
        ]);
        let mut engine = engine(Fake::new(listing));
        assert!(engine.set(vec![bind("a", "LOGO+a")]).is_empty());
        let sent = requests(&mut engine);
        assert_eq!(sent[0], "keyword unbind SUPER, A");
        assert!(sent[1].starts_with("[[BATCH]]keyword bind SUPER, A,"));
    }

    #[test]
    fn taking_a_shortcut_back_unbinds_its_key() {
        let mut engine = engine(Fake::new(json!([])));
        engine.set(vec![bind("a", "LOGO+a"), bind("b", "LOGO+b")]);
        requests(&mut engine);
        engine.set(vec![bind("b", "LOGO+b")]);
        assert_eq!(requests(&mut engine), ["keyword unbind SUPER, A"]);
    }

    #[test]
    fn a_reload_makes_the_binds_again() {
        let mut engine = engine(Fake::new(json!([])));
        engine.set(vec![bind("a", "LOGO+a")]);
        requests(&mut engine);
        assert!(engine.reload().is_empty());
        let sent = requests(&mut engine);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with("[[BATCH]]keyword bind SUPER, A,"));
    }

    #[test]
    fn a_reload_reports_keys_the_new_config_binds() {
        let mut engine = engine(Fake::new(json!([])));
        engine.set(vec![bind("a", "LOGO+a")]);
        engine.binds_mut().socket.listing = json!([
            {"modmask": 64, "submap": "", "key": "A", "dispatcher": "killactive", "arg": ""}
        ])
        .to_string();
        assert_eq!(engine.reload(), [bind("a", "LOGO+a")]);
    }

    #[test]
    fn an_unusable_executable_path_refuses_every_bind() {
        let mut engine = Engine::new(Hyprland::new(Fake::new(json!([])), Path::new("/opt/a,b/x")));
        assert_eq!(engine.set(vec![bind("a", "LOGO+a")]), [bind("a", "LOGO+a")]);
        assert!(engine.binds_mut().socket.requests.is_empty());
    }

    #[test]
    fn only_the_reload_event_matters() {
        assert!(is_reload("configreloaded"));
        assert!(!is_reload("workspace"));
        assert!(!is_reload("activewindow"));
    }
}
