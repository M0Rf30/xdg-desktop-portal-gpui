//! The sway backend: binds made at run time over sway's IPC.
//!
//! sway runs `bindsym` sent as a `RUN_COMMAND` like one from its config, so the portal needs
//! no file. A shortcut is two binds on the same key, `bindsym` for the press that runs
//! `--activate APP SHORTCUT` and `bindsym --release` that runs `--deactivate`, which gives
//! the portal real key releases ([`Mode::PressRelease`]). Taking a shortcut back is
//! `unbindsym` of both. Every bind is its own request, so the reply says which of them sway
//! refused (a key name it does not know) and the portal can show that shortcut as unbound.
//!
//! sway forgets runtime binds when it reloads its config, and tells so with a `workspace`
//! event whose change is `reload`: [`watch`] reports it and the engine makes the binds again
//! ([`super::runtime`]).
//!
//! `bindsym` overwrites a bind on the same key without a word, and the portal must not take a
//! key away from the user. The keys the user's config binds in the default mode are read from
//! `GET_CONFIG` and the files it includes ([`super::sway_config`]); a shortcut on one of them
//! is refused. A bind the user made later with `swaymsg` cannot be seen.
//!
//! Application and shortcut ids reach sway's command parser, which splits on `;` and `,` and
//! has its own rules for quotes and variables, so they are sent hex-encoded when they are
//! not plain ([`super::args`]) and the executable's path must be plain too.

use std::{collections::HashSet, io, path::Path, sync::mpsc, time::Duration};

use serde_json::Value;

use super::{
    Bind, args,
    runtime::{self, Binds, Msg, Runtime},
    sway_config::{self, Included},
};
use crate::compositor::sway::{self as ipc, Ipc};
use futures::channel::mpsc as async_mpsc;

/// The IPC message that returns the main config file.
const GET_CONFIG: u32 = 9;

/// How long to wait before trying sway's event stream again.
const RECONNECT: Duration = Duration::from_secs(5);

/// What the backend asks of sway; a fake stands in for it in the tests.
pub trait Commands: Send + 'static {
    /// Runs one command and returns the `RUN_COMMAND` reply: one result per command.
    fn run(&mut self, command: &str) -> io::Result<Value>;
    /// The text of the user's config file.
    fn config(&mut self) -> io::Result<String>;
    /// The files an `include` argument names in a config file of the directory `base`.
    fn include(&mut self, pattern: &str, base: &Path) -> Vec<Included>;
}

/// The binds of one sway.
pub struct Sway<C> {
    commands: C,
    /// The path of the executable as the binds spell it; `None` when it cannot be spelled.
    exe: Option<String>,
    /// Whether sway knows `--no-repeat`; older versions do not.
    no_repeat: bool,
    /// The keys the user's config binds, canonical (see [`sway_config::canonical`]).
    user: HashSet<String>,
}

impl<C: Commands> Sway<C> {
    pub fn new(commands: C, exe: &Path) -> Self {
        let plain = args::plain_path(exe).map(str::to_owned);
        if plain.is_none() {
            log::warn!(
                "{} has characters that sway's command language could misread: \
                 shortcuts cannot be bound",
                exe.display()
            );
        }
        Self {
            commands,
            exe: plain,
            no_repeat: true,
            user: HashSet::new(),
        }
    }

    fn run(&mut self, command: &str) -> Result<(), String> {
        let reply = self
            .commands
            .run(command)
            .map_err(|e| format!("cannot reach sway: {e}"))?;
        outcome(&reply)
    }
}

/// The `bindsym` of the press of `bind`: it runs `exe --activate APP SHORTCUT`.
fn press_command(exe: &str, bind: &Bind, no_repeat: bool) -> String {
    format!(
        "bindsym {}{} exec {exe} --activate {} {}",
        if no_repeat { "--no-repeat " } else { "" },
        bind.trigger.sway(),
        args::encode(&bind.app_id),
        args::encode(&bind.shortcut_id),
    )
}

/// The `bindsym --release` of `bind`: it runs `exe --deactivate APP SHORTCUT`.
fn release_command(exe: &str, bind: &Bind) -> String {
    format!(
        "bindsym --release {} exec {exe} --deactivate {} {}",
        bind.trigger.sway(),
        args::encode(&bind.app_id),
        args::encode(&bind.shortcut_id),
    )
}

/// The `unbindsym` of the press (or, with `release`, the release) of `bind`.
fn unbind_command(bind: &Bind, release: bool) -> String {
    format!(
        "unbindsym {}{}",
        if release { "--release " } else { "" },
        bind.trigger.sway()
    )
}

/// Reads a `RUN_COMMAND` reply, `[{"success": true}, ...]`: `Ok` when every command worked,
/// the errors sway gave otherwise. A result that succeeds with an `error` text is sway
/// warning about the bind (an override, say), and counts as a refusal.
fn outcome(reply: &Value) -> Result<(), String> {
    let Some(results) = reply.as_array().filter(|r| !r.is_empty()) else {
        return Err(format!("unexpected reply from sway: {reply}"));
    };
    let errors: Vec<&str> = results
        .iter()
        .filter_map(|result| {
            let error = result["error"].as_str().filter(|e| !e.is_empty());
            match (result["success"] == true, error) {
                (true, None) => None,
                (_, error) => Some(error.unwrap_or("failed")),
            }
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

impl<C: Commands> Binds for Sway<C> {
    fn prepare(&mut self) {
        match self.commands.config() {
            Ok(text) => {
                let commands = &mut self.commands;
                self.user =
                    sway_config::bindings(&text, &sway_config::config_dir(), &mut |p, base| {
                        commands.include(p, base)
                    });
            }
            Err(e) => {
                log::warn!("cannot read sway's config to avoid its keys: {e}");
                self.user.clear();
            }
        }
    }

    fn bind(&mut self, bind: &Bind) -> Result<(), String> {
        let exe = self.exe.clone().ok_or_else(|| {
            "the portal's executable has a path sway's command language cannot carry".to_owned()
        })?;
        let combo = bind.trigger.sway();
        if sway_config::canonical(&combo).is_some_and(|c| self.user.contains(&c)) {
            return Err(format!("{combo} is already bound in the sway config"));
        }
        let mut press = self.run(&press_command(&exe, bind, self.no_repeat));
        if press.is_err() && self.no_repeat {
            // Without the flag sway would take it for a key name: an older sway.
            let retry = self.run(&press_command(&exe, bind, false));
            if retry.is_ok() {
                log::info!("sway does not know bindsym --no-repeat: key repeat will activate");
                self.no_repeat = false;
            }
            press = retry;
        }
        if let Err(e) = press {
            // A refusal with an error text may still have installed the bind.
            self.unbind(bind);
            return Err(e);
        }
        self.run(&release_command(&exe, bind)).inspect_err(|_| {
            self.unbind(bind);
        })
    }

    fn unbind(&mut self, bind: &Bind) {
        for release in [false, true] {
            if let Err(e) = self.run(&unbind_command(bind, release)) {
                log::debug!("unbindsym of {}: {e}", bind.trigger.sway());
            }
        }
    }
}

/// The connection to sway the backend sends its commands on, opened when needed and again
/// after an error (sway restarted, the socket dropped).
#[derive(Default)]
pub struct Live {
    ipc: Option<Ipc>,
}

impl Live {
    fn request(&mut self, kind: u32, payload: &str) -> io::Result<Value> {
        if let Some(mut ipc) = self.ipc.take()
            && let Ok(reply) = ipc.request(kind, payload)
        {
            self.ipc = Some(ipc);
            return Ok(reply);
        }
        let mut ipc = Ipc::connect()?;
        let reply = ipc.request(kind, payload)?;
        self.ipc = Some(ipc);
        Ok(reply)
    }
}

impl Commands for Live {
    fn run(&mut self, command: &str) -> io::Result<Value> {
        self.request(ipc::RUN_COMMAND, command)
    }

    fn config(&mut self) -> io::Result<String> {
        let reply = self.request(GET_CONFIG, "")?;
        reply["config"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("no config in the reply"))
    }

    fn include(&mut self, pattern: &str, base: &Path) -> Vec<Included> {
        sway_config::read_includes(pattern, base)
    }
}

/// What a sway event means to the backend.
#[derive(Debug, PartialEq, Eq)]
enum Event {
    /// sway reloaded its config and dropped the runtime binds.
    Reload,
    /// sway is exiting.
    Shutdown,
    Other,
}

fn event(kind: u32, payload: &Value) -> Event {
    match kind {
        ipc::EVENT_WORKSPACE if payload["change"] == "reload" => Event::Reload,
        ipc::EVENT_SHUTDOWN => Event::Shutdown,
        _ => Event::Other,
    }
}

/// Starts the backend: the worker that owns the binds, and the watcher of reloads.
pub fn start(exe: &Path) -> (Runtime, async_mpsc::UnboundedReceiver<Vec<Bind>>) {
    runtime::start(Sway::new(Live::default(), exe), watch)
}

/// Follows sway's events on a thread of its own and reports each config reload; after a
/// lost connection it reports one too, since binds may have been lost meanwhile.
fn watch(messages: mpsc::Sender<Msg>) {
    std::thread::spawn(move || {
        let mut first = true;
        loop {
            match follow(&messages, !first) {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => log::debug!("sway's event stream ended: {e}"),
            }
            first = false;
            std::thread::sleep(RECONNECT);
        }
    });
}

/// Reads events until sway shuts down or the stream breaks. `Ok(false)` when the worker is
/// gone.
fn follow(messages: &mpsc::Sender<Msg>, announce: bool) -> io::Result<bool> {
    let mut ipc = Ipc::connect()?;
    ipc.subscribe(&["workspace", "shutdown"])?;
    if announce && messages.send(Msg::Reloaded).is_err() {
        return Ok(false);
    }
    loop {
        let (kind, payload) = ipc.event()?;
        match event(kind, &payload) {
            Event::Reload => {
                if messages.send(Msg::Reloaded).is_err() {
                    return Ok(false);
                }
            }
            Event::Shutdown => return Ok(true),
            Event::Other => {}
        }
    }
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
    fn a_shortcut_is_a_press_bind_and_a_release_bind() {
        let b = bind("toggle", "LOGO+SHIFT+t");
        assert_eq!(
            press_command(EXE, &b, true),
            "bindsym --no-repeat Shift+Mod4+t exec \
             /usr/bin/xdg-desktop-portal-gpui --activate org.example.App toggle"
        );
        assert_eq!(
            press_command(EXE, &b, false),
            "bindsym Shift+Mod4+t exec \
             /usr/bin/xdg-desktop-portal-gpui --activate org.example.App toggle"
        );
        assert_eq!(
            release_command(EXE, &b),
            "bindsym --release Shift+Mod4+t exec \
             /usr/bin/xdg-desktop-portal-gpui --deactivate org.example.App toggle"
        );
        assert_eq!(unbind_command(&b, false), "unbindsym Shift+Mod4+t");
        assert_eq!(unbind_command(&b, true), "unbindsym --release Shift+Mod4+t");
    }

    #[test]
    fn key_binds_carry_no_mouse_only_flags() {
        // sway reads `--exclude-titlebar`, `--whole-window` and `--border` as marking a mouse
        // bind and then fails on the key name ("Unknown button F9").
        let b = bind("toggle", "CTRL+ALT+F9");
        for command in [press_command(EXE, &b, true), release_command(EXE, &b)] {
            for flag in ["--exclude-titlebar", "--whole-window", "--border"] {
                assert!(!command.contains(flag), "{flag} in {command:?}");
            }
        }
    }

    #[test]
    fn keys_with_punctuation_are_spelled_as_names() {
        let b = bind("x", "LOGO+,");
        assert!(press_command(EXE, &b, true).contains(" Mod4+comma exec "));
        let b = bind("x", "LOGO+;");
        assert!(press_command(EXE, &b, true).contains(" Mod4+semicolon exec "));
    }

    #[test]
    fn ids_cannot_inject_a_second_command() {
        let hostile = [
            "x; exec evil",
            "x, exec evil",
            "x\nexec evil",
            "x' ; exec 'evil",
            "x\" ; exec \"evil",
            "x\\",
            "$(evil)",
            "[con_id=1] kill",
        ];
        for id in hostile {
            let b = bind_of(id, id, "LOGO+a");
            for command in [press_command(EXE, &b, true), release_command(EXE, &b)] {
                assert_eq!(command.lines().count(), 1, "{command:?}");
                for forbidden in [';', ',', '\n', '\'', '"', '\\', '$', '[', '`'] {
                    assert!(!command.contains(forbidden), "{forbidden:?} in {command:?}");
                }
            }
        }
    }

    #[test]
    fn replies_are_read_per_command() {
        assert_eq!(outcome(&json!([{"success": true}])), Ok(()));
        assert_eq!(
            outcome(
                &json!([{"success": false, "parse_error": true, "error": "Unknown/invalid key 'Foo'"}])
            ),
            Err("Unknown/invalid key 'Foo'".into())
        );
        assert_eq!(
            outcome(&json!([{"success": true}, {"success": false}])),
            Err("failed".into())
        );
        // A warning on a success is a refusal: the key was not free.
        assert!(outcome(&json!([{"success": true, "error": "Overwriting binding"}])).is_err());
        assert!(outcome(&json!([])).is_err());
        assert!(outcome(&json!({"success": true})).is_err());
    }

    /// A sway with a config text, a list of commands it ran, and keys it does not know.
    struct Fake {
        config: String,
        ran: Vec<String>,
        unknown_keys: Vec<&'static str>,
        old: bool,
    }

    impl Fake {
        fn new(config: &str) -> Self {
            Self {
                config: config.into(),
                ran: Vec::new(),
                unknown_keys: Vec::new(),
                old: false,
            }
        }
    }

    impl Commands for Fake {
        fn run(&mut self, command: &str) -> io::Result<Value> {
            self.ran.push(command.to_owned());
            if self.old && command.contains("--no-repeat") {
                return Ok(json!([{"success": false, "error": "Unknown key '--no-repeat'"}]));
            }
            if let Some(key) = self.unknown_keys.iter().find(|k| command.contains(*k)) {
                return Ok(json!([{"success": false, "error": format!("Unknown key '{key}'")}]));
            }
            Ok(json!([{"success": true}]))
        }

        fn config(&mut self) -> io::Result<String> {
            Ok(self.config.clone())
        }

        fn include(&mut self, _: &str, _: &Path) -> Vec<Included> {
            Vec::new()
        }
    }

    fn engine(fake: Fake) -> Engine<Sway<Fake>> {
        Engine::new(Sway::new(fake, Path::new(EXE)))
    }

    fn ran(engine: &mut Engine<Sway<Fake>>) -> Vec<String> {
        std::mem::take(&mut engine.binds_mut().commands.ran)
    }

    #[test]
    fn a_key_sway_refuses_is_reported_and_leaves_nothing_behind() {
        let mut fake = Fake::new("");
        fake.unknown_keys.push("XF86Launch1");
        let mut engine = engine(fake);
        let refused = engine.set(vec![
            bind("ok", "LOGO+a"),
            bind_of("org.example.App", "bad", "LOGO+XF86Launch1"),
        ]);
        assert_eq!(refused, [bind("bad", "LOGO+XF86Launch1")]);
        let commands = ran(&mut engine);
        // The good shortcut got both binds; the bad one tried the press, with and without
        // `--no-repeat`, then took back whatever the refusal may have installed.
        assert_eq!(commands.len(), 6);
        assert!(commands[4].starts_with("unbindsym"));
        assert!(commands[0].starts_with("bindsym --no-repeat"));
        assert!(commands[1].starts_with("bindsym --release"));
    }

    #[test]
    fn a_failed_release_bind_takes_the_press_bind_back() {
        let mut sway = Sway::new(Fake::new(""), Path::new(EXE));
        sway.commands.unknown_keys.push("--release");
        let result = sway.bind(&bind("x", "LOGO+a"));
        assert!(result.is_err());
        let ran = &sway.commands.ran;
        assert_eq!(
            ran.last().map(String::as_str),
            Some("unbindsym --release Mod4+a")
        );
        assert!(ran.iter().any(|c| c == "unbindsym Mod4+a"));
    }

    #[test]
    fn the_users_own_keys_are_never_overwritten() {
        let config = "set $mod Mod4\nbindsym $mod+Return exec foot\nbindsym $mod+Shift+q kill\n";
        let mut engine = engine(Fake::new(config));
        let refused = engine.set(vec![
            bind("term", "LOGO+Return"),
            bind("quit", "SHIFT+LOGO+q"),
            bind("free", "LOGO+F9"),
        ]);
        assert_eq!(
            refused,
            [bind("term", "LOGO+Return"), bind("quit", "SHIFT+LOGO+q")]
        );
        let commands = ran(&mut engine);
        assert_eq!(commands.len(), 2);
        assert!(commands.iter().all(|c| c.contains("Mod4+F9")));
    }

    #[test]
    fn an_older_sway_gets_binds_without_no_repeat() {
        let mut fake = Fake::new("");
        fake.old = true;
        let mut engine = engine(fake);
        assert!(
            engine
                .set(vec![bind("a", "LOGO+a"), bind("b", "LOGO+b")])
                .is_empty()
        );
        let commands = ran(&mut engine);
        // a: failed press, retried press, release. b: press and release straight away.
        assert_eq!(commands.len(), 5);
        assert!(commands[1].starts_with("bindsym Mod4+a"));
        assert!(commands[3].starts_with("bindsym Mod4+b"));
    }

    #[test]
    fn a_reload_makes_the_binds_again_and_sees_the_new_config() {
        let mut engine = engine(Fake::new(""));
        engine.set(vec![bind("a", "LOGO+a"), bind("b", "LOGO+b")]);
        ran(&mut engine);
        // The user edited the config to bind Super+b, then reloaded.
        engine.binds_mut().commands.config = "bindsym Mod4+b exec foo\n".into();
        assert_eq!(engine.reload(), [bind("b", "LOGO+b")]);
        let commands = ran(&mut engine);
        assert_eq!(commands.len(), 2);
        assert!(commands[0].contains("Mod4+a"));
    }

    #[test]
    fn an_unusable_executable_path_refuses_every_bind() {
        let mut engine = Engine::new(Sway::new(Fake::new(""), Path::new("/opt/my apps/x")));
        assert_eq!(engine.set(vec![bind("a", "LOGO+a")]), [bind("a", "LOGO+a")]);
        assert!(engine.binds_mut().commands.ran.is_empty());
    }

    #[test]
    fn reload_and_shutdown_events_are_told_apart() {
        assert_eq!(
            event(ipc::EVENT_WORKSPACE, &json!({"change": "reload"})),
            Event::Reload
        );
        assert_eq!(
            event(ipc::EVENT_WORKSPACE, &json!({"change": "focus"})),
            Event::Other
        );
        assert_eq!(
            event(ipc::EVENT_SHUTDOWN, &json!({"change": "exit"})),
            Event::Shutdown
        );
        assert_eq!(
            event(ipc::EVENT_WINDOW, &json!({"change": "reload"})),
            Event::Other
        );
    }

    /// Needs a running sway (`SWAYSOCK` names it, a headless one will do): the commands the
    /// backend sends are the ones sway's parser takes, for a plain id and for a hostile one.
    /// sway refuses to `unbindsym` a key nothing is bound to, which tells that both binds were
    /// made and that [`Binds::unbind`] takes them back. A fake cannot tell a flag sway reads as
    /// something else.
    #[test]
    #[ignore = "needs a running sway"]
    fn a_real_sway_takes_and_gives_back_the_binds() {
        let mut sway = Sway::new(Live::default(), Path::new(EXE));
        sway.prepare();
        let unbound = |sway: &mut Sway<Live>, b: &Bind, release: bool| {
            let reply = sway
                .commands
                .run(&unbind_command(b, release))
                .expect("sway answers");
            outcome(&reply)
        };
        for b in [
            bind("toggle", "CTRL+ALT+F12"),
            bind("x; exec touch /nonexistent/evil", "CTRL+ALT+F11"),
        ] {
            sway.bind(&b)
                .expect("sway takes the press and release binds");
            sway.unbind(&b);
            assert!(unbound(&mut sway, &b, false).is_err(), "{b:?} press bind");
            assert!(unbound(&mut sway, &b, true).is_err(), "{b:?} release bind");
        }
    }
}
