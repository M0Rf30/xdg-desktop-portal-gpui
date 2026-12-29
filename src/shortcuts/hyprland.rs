//! The Hyprland backend: binds made at run time over Hyprland's command socket.
//!
//! A shortcut is two binds: one runs `EXE --activate APP SHORTCUT` on the press and one
//! `--deactivate` on the release, so the portal sees real key releases
//! ([`Mode::PressRelease`]). Hyprland has two ways to make them at run time, and
//! [`Hyprland::prepare`] asks which one the running Hyprland speaks:
//!
//! - Hyprland 0.55 and later read a Lua config and dropped the old command language.
//!   `eval` runs a Lua string: `hl.bind("SUPER + SHIFT + T", hl.dsp.exec_cmd(...))` and
//!   `hl.bind(..., {release = true})`, both in one `eval`, and `hl.unbind("SUPER + SHIFT + T")`
//!   takes them back. The answer is `ok` or `error: ...`. These binds carry
//!   [`MARK`] as their description, which is how `j/binds` tells them from the user's: a
//!   Lua bind lists a reference where the old ones listed the command.
//! - Earlier versions take `keyword bind` like a line of `hyprland.conf`: two commands sent in
//!   one `[[BATCH]]`, `bind` for the press and `bindr` for the release, and `keyword unbind
//!   MODS, KEY` takes both back. The answer to a batch says `ok` for each command and an
//!   error text otherwise; anything else refuses the shortcut.
//!
//! Hyprland drops runtime binds when it reloads its config and announces it with a
//! `configreloaded` event on its event socket: [`watch`] reports it and the engine makes the
//! binds again ([`super::runtime`]).
//!
//! Hyprland keeps two binds on one key, and `unbind` removes every bind on it, so the portal
//! looks at `j/binds` first and refuses a key the user's config binds. A bind of its own
//! that a crashed portal left behind is removed before the key is bound again.
//!
//! Application and shortcut ids reach Hyprland's config parser (`,` separates the fields and
//! `;` the commands of a batch) or its Lua interpreter (a string literal), and then a shell.
//! They are sent hex-encoded when they are not plain ([`super::args`]), the executable's path
//! must be plain too, and a key name is only accepted when it is a keysym-like word: the
//! name comes from the application's preferred trigger.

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

/// The description of the binds the portal makes in a Lua-configured Hyprland, which `j/binds`
/// lists back so a bind of the portal's (from this or an earlier run) is told from the user's.
const MARK: &str = "xdg-desktop-portal-gpui";

/// The command language a Hyprland takes binds in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dialect {
    /// `keyword bind` and `keyword unbind`, up to Hyprland 0.54.
    Keyword,
    /// `eval` of Lua code, from Hyprland 0.55 on.
    Lua,
}

/// A key as Hyprland tells it apart: the modifier mask and the lowercase key name.
type Key = (u64, String);

/// The binds of one Hyprland.
pub struct Hyprland<S> {
    socket: S,
    dialect: Dialect,
    /// The path of the executable as the binds spell it; `None` when it cannot be spelled.
    exe: Option<String>,
    /// Keys the user's config binds, in any submap.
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

/// Whether `bind`'s key is a word Hyprland can only read as a key name: the application's
/// preferred trigger decides what it is, and a `,`, `;` or quote in it would reach Hyprland's
/// command parser or its Lua interpreter.
fn spellable(bind: &Bind) -> bool {
    let key = bind.trigger.hyprland().1;
    !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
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

/// The key of `bind` as Lua's `hl.bind` and `hl.unbind` spell it: `SUPER + SHIFT + T`.
fn lua_keys(bind: &Bind) -> String {
    let (mods, key) = bind.trigger.hyprland();
    mods.split_whitespace()
        .chain([key.as_str()])
        .collect::<Vec<_>>()
        .join(" + ")
}

/// One `hl.bind` of `bind` that runs `exe` with `event`; a release bind when `release`.
fn lua_bind(exe: &str, event: &str, release: bool, bind: &Bind) -> String {
    let release = if release { "release = true, " } else { "" };
    format!(
        "hl.bind(\"{}\", hl.dsp.exec_cmd(\"{exe} {event} {} {}\"), {{{release}description = \"{MARK}\"}})",
        lua_keys(bind),
        args::encode(&bind.app_id),
        args::encode(&bind.shortcut_id),
    )
}

/// The `eval` that makes both binds of `bind`: the press and the release.
fn lua_bind_request(exe: &str, bind: &Bind) -> String {
    format!(
        "eval {} {}",
        lua_bind(exe, "--activate", false, bind),
        lua_bind(exe, "--deactivate", true, bind),
    )
}

fn lua_unbind_request(bind: &Bind) -> String {
    format!("eval hl.unbind(\"{}\")", lua_keys(bind))
}

/// The keys the binds in `listing` (the answer to `j/binds`) use: those of the user's
/// config, and the portal's own: Lua binds described as [`MARK`], and old-style binds that
/// run `exe --activate` or `--deactivate`.
fn keys(listing: &Value, exe: &str) -> (HashSet<Key>, HashSet<Key>) {
    let (mut taken, mut ours) = (HashSet::new(), HashSet::new());
    for entry in listing.as_array().into_iter().flatten() {
        let Some(key) = entry["key"].as_str().filter(|k| !k.is_empty()) else {
            continue;
        };
        let key = (entry["modmask"].as_u64().unwrap_or(0), key.to_lowercase());
        let arg = entry["arg"].as_str().unwrap_or_default();
        let runs_exe = entry["dispatcher"] == "exec"
            && [" --activate ", " --deactivate "]
                .iter()
                .any(|flag| arg.starts_with(&format!("{exe}{flag}")));
        let is_ours = entry["description"] == MARK || runs_exe;
        if is_ours {
            ours.insert(key);
        } else {
            // A submap's bind counts too: unbinding the portal's takes every bind on the key
            // with it, whatever the submap.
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
            dialect: Dialect::Keyword,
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

    fn unbind_request(&self, bind: &Bind) -> String {
        match self.dialect {
            Dialect::Keyword => unbind_line(bind),
            Dialect::Lua => lua_unbind_request(bind),
        }
    }

    /// Learns the dialect: only a Hyprland with a Lua config runs `eval`, which answers `ok`;
    /// an older one does not know the request. An unreachable Hyprland leaves it as it was.
    fn detect_dialect(&mut self) {
        if let Ok(answer) = self.request("eval return true") {
            self.dialect = if all_ok(&answer) {
                Dialect::Lua
            } else {
                Dialect::Keyword
            };
        }
    }
}

impl<S: Socket> Binds for Hyprland<S> {
    fn prepare(&mut self) {
        let Some(exe) = self.exe.clone() else {
            return;
        };
        self.detect_dialect();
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
        if !spellable(bind) {
            return Err(format!(
                "{} is not a key name Hyprland can be given",
                bind.trigger.xdg()
            ));
        }
        let key = key_of(bind);
        if self.taken.contains(&key) {
            let (mods, key) = bind.trigger.hyprland();
            return Err(format!(
                "{mods} {key} is already bound in the Hyprland config"
            ));
        }
        if self.ours.remove(&key) {
            self.request(&self.unbind_request(bind))?;
        }
        let request = match self.dialect {
            Dialect::Keyword => bind_request(&exe, bind),
            Dialect::Lua => lua_bind_request(&exe, bind),
        };
        let answer = self.request(&request)?;
        if all_ok(&answer) {
            Ok(())
        } else {
            self.unbind(bind);
            Err(answer.trim().to_owned())
        }
    }

    fn unbind(&mut self, bind: &Bind) {
        if !spellable(bind) {
            return;
        }
        match self.request(&self.unbind_request(bind)) {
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
        // The submap's key is taken too: an unbind would remove that bind.
        assert_eq!(
            taken,
            HashSet::from([
                (64, "q".to_owned()),
                (0, "left".to_owned()),
                (8, "x".to_owned())
            ])
        );
        assert_eq!(
            ours,
            HashSet::from([(64, "t".to_owned()), (4, "r".to_owned())])
        );
    }

    /// A Hyprland with a `j/binds` listing, a list of requests it got, and keys it refuses.
    /// It speaks the `keyword` dialect unless `lua` is set, as an older Hyprland does not know
    /// `eval`.
    struct Fake {
        listing: String,
        requests: Vec<String>,
        refuses: Vec<&'static str>,
        lua: bool,
    }

    impl Fake {
        fn new(listing: Value) -> Self {
            Self {
                listing: listing.to_string(),
                requests: Vec::new(),
                refuses: Vec::new(),
                lua: false,
            }
        }

        fn lua(listing: Value) -> Self {
            Self {
                lua: true,
                ..Self::new(listing)
            }
        }
    }

    impl Socket for Fake {
        fn request(&mut self, command: &str) -> io::Result<String> {
            self.requests.push(command.to_owned());
            if command == "j/binds" {
                return Ok(self.listing.clone());
            }
            if command.starts_with("eval ") && !self.lua {
                return Ok("unknown request".into());
            }
            if self.refuses.iter().any(|k| command.contains(k)) {
                return Ok(if self.lua {
                    "error: hl.bind: failed to create bind: Unknown key".into()
                } else {
                    "ok\n\nInvalid key".into()
                });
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
            .filter(|r| r != "j/binds" && r != "eval return true")
            .collect()
    }

    #[test]
    fn a_refused_bind_is_reported_and_removed() {
        let mut fake = Fake::new(json!([]));
        fake.refuses.push("XF86Launch1");
        let mut engine = engine(fake);
        let refused = engine.set(vec![bind("ok", "LOGO+a"), bind("bad", "LOGO+XF86Launch1")]);
        assert_eq!(refused, [bind("bad", "LOGO+XF86Launch1")]);
        let sent = requests(&mut engine);
        assert_eq!(sent.len(), 3);
        assert!(sent[0].starts_with("[[BATCH]]keyword bind SUPER, A,"));
        assert!(sent[1].starts_with("[[BATCH]]keyword bind SUPER, XF86Launch1,"));
        // What the failed batch may have left is taken back.
        assert_eq!(sent[2], "keyword unbind SUPER, XF86Launch1");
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

    fn lua_engine(listing: Value) -> Engine<Hyprland<Fake>> {
        engine(Fake::lua(listing))
    }

    #[test]
    fn a_lua_shortcut_is_one_eval_of_a_press_and_a_release_bind() {
        let b = bind("toggle", "LOGO+SHIFT+t");
        assert_eq!(
            lua_bind_request(EXE, &b),
            "eval hl.bind(\"SUPER + SHIFT + T\", hl.dsp.exec_cmd(\
             \"/usr/bin/xdg-desktop-portal-gpui --activate org.example.App toggle\"), \
             {description = \"xdg-desktop-portal-gpui\"}) \
             hl.bind(\"SUPER + SHIFT + T\", hl.dsp.exec_cmd(\
             \"/usr/bin/xdg-desktop-portal-gpui --deactivate org.example.App toggle\"), \
             {release = true, description = \"xdg-desktop-portal-gpui\"})"
        );
        assert_eq!(
            lua_unbind_request(&b),
            "eval hl.unbind(\"SUPER + SHIFT + T\")"
        );
        assert_eq!(lua_keys(&bind("m", "XF86AudioMute")), "XF86AudioMute");
        assert_eq!(lua_keys(&bind("c", "CTRL+KP_5")), "CTRL + KP_5");
    }

    #[test]
    fn the_dialect_follows_whether_hyprland_runs_eval() {
        let mut old = engine(Fake::new(json!([])));
        old.set(vec![bind("a", "LOGO+a")]);
        assert_eq!(old.binds_mut().dialect, Dialect::Keyword);
        let mut new = lua_engine(json!([]));
        new.set(vec![bind("a", "LOGO+a")]);
        assert_eq!(new.binds_mut().dialect, Dialect::Lua);
        let sent = requests(&mut new);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with("eval hl.bind(\"SUPER + A\""));
    }

    #[test]
    fn lua_binds_are_told_from_the_users_by_their_description() {
        let listing = json!([
            {"modmask": 64, "submap": "", "key": "Q", "description": "",
             "dispatcher": "HL.Dispatcher(exec_cmd)", "arg": "6"},
            {"modmask": 64, "submap": "", "key": "T", "description": MARK,
             "dispatcher": "HL.Dispatcher(exec_cmd)", "arg": "7", "release": true},
            // A user bind that merely has a description is the user's.
            {"modmask": 4, "submap": "", "key": "R", "description": "reload",
             "dispatcher": "HL.Dispatcher(exec_cmd)", "arg": "8"},
        ]);
        let (taken, ours) = keys(&listing, EXE);
        assert_eq!(
            taken,
            HashSet::from([(64, "q".to_owned()), (4, "r".to_owned())])
        );
        assert_eq!(ours, HashSet::from([(64, "t".to_owned())]));
    }

    #[test]
    fn a_refused_lua_bind_is_reported_and_removed() {
        let mut fake = Fake::lua(json!([]));
        fake.refuses.push("XF86Launch1");
        let mut engine = engine(fake);
        let refused = engine.set(vec![bind("ok", "LOGO+a"), bind("bad", "LOGO+XF86Launch1")]);
        assert_eq!(refused, [bind("bad", "LOGO+XF86Launch1")]);
        let sent = requests(&mut engine);
        assert_eq!(sent.len(), 3);
        assert!(sent[1].starts_with("eval hl.bind(\"SUPER + XF86Launch1\""));
        // What the failed eval may have left is taken back.
        assert_eq!(sent[2], "eval hl.unbind(\"SUPER + XF86Launch1\")");
    }

    #[test]
    fn a_lua_bind_a_crashed_portal_left_is_replaced_and_the_users_key_is_kept() {
        let listing = json!([
            {"modmask": 64, "submap": "", "key": "A", "description": MARK,
             "dispatcher": "HL.Dispatcher(exec_cmd)", "arg": "7"},
            {"modmask": 64, "submap": "", "key": "RETURN", "description": "",
             "dispatcher": "HL.Dispatcher(exec_cmd)", "arg": "6"},
        ]);
        let mut engine = lua_engine(listing);
        let refused = engine.set(vec![bind("a", "LOGO+a"), bind("term", "LOGO+Return")]);
        assert_eq!(refused, [bind("term", "LOGO+Return")]);
        let sent = requests(&mut engine);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], "eval hl.unbind(\"SUPER + A\")");
        assert!(sent[1].starts_with("eval hl.bind(\"SUPER + A\""));
    }

    #[test]
    fn nothing_the_application_names_can_inject_a_command_or_lua_code() {
        for dialect_fake in [Fake::new(json!([])), Fake::lua(json!([]))] {
            let mut engine = engine(dialect_fake);
            // Ids are hex-encoded when they are not plain.
            let hostile = bind_of("x\"); os.execute(\"evil\") --", "x, exec, evil;", "LOGO+a");
            assert!(engine.set(vec![hostile]).is_empty());
            for request in requests(&mut engine) {
                assert!(!request.contains("os.execute"), "{request:?}");
                assert!(!request.contains("evil"), "{request:?}");
            }
            // The key name is the application's preferred trigger; one that is not a key
            // name does not parse (see the trigger tests), so no bind can carry it.
            for key in [
                "a\"), os.execute(\"evil\") --",
                "a, exec, evil",
                "a; keyword exec evil",
                "a\nkeyword exec evil",
                "a)",
            ] {
                assert_eq!(Trigger::parse(&format!("LOGO+{key}")), None, "{key:?}");
            }
        }
    }

    /// The keys `j/binds` lists, as `(modmask, key, release, description)`.
    fn listed() -> Vec<(u64, String, bool, String)> {
        let binds = ipc::request_json("j/binds").unwrap();
        binds
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                (
                    b["modmask"].as_u64().unwrap(),
                    b["key"].as_str().unwrap().to_owned(),
                    b["release"].as_bool().unwrap_or(false),
                    b["description"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }

    /// Needs a running Hyprland 0.55 or newer (configured in Lua) whose bind `SUPER+F10` is
    /// free and whose `$XDG_RUNTIME_DIR`, `HYPRLAND_INSTANCE_SIGNATURE` are in the environment.
    /// It binds, lists, refuses and removes shortcuts for real; it leaves no bind behind.
    #[test]
    #[ignore = "needs a running Hyprland 0.55 or newer"]
    fn live_binds_are_made_listed_refused_and_removed() {
        let mut engine = Engine::new(Hyprland::new(Live, Path::new(EXE)));
        let mine = bind("toggle", "LOGO+F9");
        assert!(engine.set(vec![mine.clone()]).is_empty());
        assert_eq!(engine.binds_mut().dialect, Dialect::Lua);
        let ours: Vec<_> = listed()
            .into_iter()
            .filter(|(_, key, _, description)| key == "F9" && description == MARK)
            .collect();
        // One bind for the press and one for the release.
        assert_eq!(
            ours.iter().map(|b| (b.0, b.2)).collect::<Vec<_>>(),
            [(64, false), (64, true)]
        );

        // A key the user bound is not taken, and stays theirs.
        ipc::request(
            "eval hl.bind(\"SUPER + F10\", hl.dsp.exec_cmd(\"true\"), {description = \"user\"})",
        )
        .unwrap();
        let theirs = bind("clash", "LOGO+F10");
        assert_eq!(engine.set(vec![mine.clone(), theirs.clone()]), [theirs]);
        assert!(
            listed()
                .iter()
                .any(|(_, key, _, description)| key == "F10" && description == "user")
        );
        assert!(
            !listed()
                .iter()
                .any(|(_, key, _, description)| key == "F10" && description == MARK)
        );
        ipc::request("eval hl.unbind(\"SUPER + F10\")").unwrap();

        // A key name that is code is refused before Hyprland is asked.
        let hostile = bind("evil", "LOGO+a\"), os.execute(\"x\") --");
        assert_eq!(engine.set(vec![hostile.clone()]), [hostile]);
        assert!(
            !listed()
                .iter()
                .any(|(_, key, _, description)| key == "F9" && description == MARK)
        );
    }

    #[test]
    fn only_the_reload_event_matters() {
        assert!(is_reload("configreloaded"));
        assert!(!is_reload("workspace"));
        assert!(!is_reload("activewindow"));
    }
}
