//! Keeps niri's view of the shortcuts, the bind file, in step with the live sessions.
//!
//! One worker thread owns the file. [`Niri::set`] hands it the complete list of binds the
//! sessions want; it writes them, and when niri's config includes the file it waits for niri's
//! `ConfigLoaded` event. A config that fails to load (a key name niri does not know, or a
//! rule of the user's that now clashes) is not left broken: the worker takes the new binds
//! back one by one, asking `niri validate` after each, and reports the ones niri refused so
//! they can be shown as unbound. The same happens when a config reload fails on its own
//! later, for instance after the user edits their config.

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use futures::channel::{mpsc as async_mpsc, oneshot};

use super::{Bind, Mode, kdl, trigger::Trigger};

/// How long to wait for niri to report the config it loaded after the file changed.
const RELOAD_WAIT: Duration = Duration::from_secs(3);

/// Reload failures this soon after the worker's own write are its own intermediate states
/// (niri reports each reload it made), not the user's edit.
const SETTLE: Duration = Duration::from_secs(3);

enum Msg {
    Set(Vec<Bind>, oneshot::Sender<Vec<Bind>>),
    Reloaded { failed: bool },
}

/// The handle to the worker.
pub struct Niri {
    messages: mpsc::Sender<Msg>,
    release: Arc<AtomicBool>,
}

impl Niri {
    /// Starts the worker for the bind file `file`. The receiver yields binds that niri
    /// refused after the fact, when no [`Niri::set`] was waiting for the answer.
    pub fn start(file: PathBuf) -> (Self, async_mpsc::UnboundedReceiver<Vec<Bind>>) {
        let (messages, inbox) = mpsc::channel();
        let (refused, late) = async_mpsc::unbounded();
        let release = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicBool::new(false));
        watch(messages.clone(), connected.clone());
        let worker = Worker {
            file,
            exe: executable(),
            config: kdl::niri_config(),
            inbox,
            backlog: VecDeque::new(),
            refused,
            release: release.clone(),
            connected,
            probed: false,
            desired: Vec::new(),
            good: Vec::new(),
            written: None,
            last_write: None,
        };
        std::thread::spawn(move || worker.run());
        (Self { messages, release }, late)
    }

    /// Makes `binds` the complete set niri has; returns those niri refused. Everything is
    /// refused when the worker is gone, since nothing can be bound then.
    pub async fn set(&self, binds: Vec<Bind>) -> Vec<Bind> {
        let (reply, answer) = oneshot::channel();
        if self.messages.send(Msg::Set(binds.clone(), reply)).is_err() {
            return binds;
        }
        answer.await.unwrap_or(binds)
    }

    /// Whether niri tells key releases (known after the first [`Niri::set`]).
    pub fn mode(&self) -> Mode {
        if self.release.load(Ordering::Relaxed) {
            Mode::PressRelease
        } else {
            Mode::Tap
        }
    }
}

/// The line to add to niri's config when it does not include the bind file yet.
pub fn missing_include(file: &Path) -> Option<String> {
    let config = kdl::niri_config();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    (!kdl::includes_file(&config, file)).then(|| kdl::include_line(file, home.as_deref()))
}

/// This binary's path, which the binds run. `current_exe` appends " (deleted)" after a
/// package update replaced the file; the new one is at the same path.
fn executable() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("xdg-desktop-portal-gpui"));
    match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(path) => PathBuf::from(path),
        None => exe,
    }
}

/// Splits `binds` into one bind per niri key. Two shortcuts of one application with the same
/// id are the same bind (two sessions of one app); a different shortcut on a key that is
/// taken loses it, and comes back as the second list.
pub fn dedupe(binds: Vec<Bind>) -> (Vec<Bind>, Vec<Bind>) {
    let mut kept: Vec<Bind> = Vec::new();
    let mut lost = Vec::new();
    for bind in binds {
        match kept.iter().find(|k| k.trigger == bind.trigger) {
            None => kept.push(bind),
            Some(k) if k.app_id == bind.app_id && k.shortcut_id == bind.shortcut_id => {}
            Some(_) => lost.push(bind),
        }
    }
    (kept, lost)
}

/// What taking the new binds back one by one found.
#[derive(Debug, PartialEq)]
enum Verdict {
    /// The file loads with `kept`; niri refused `rejected`.
    Settled {
        kept: Vec<Bind>,
        rejected: Vec<Bind>,
    },
    /// The config fails even without the new binds: not this backend's doing.
    Foreign,
}

/// Starts from `base`, the binds known to load, and adds `candidates` one at a time, keeping
/// those for which `loads` (write the file, ask niri) answers `Some(true)`. `None` means niri
/// cannot be asked, so nothing new is trusted.
fn settle(
    base: Vec<Bind>,
    candidates: Vec<Bind>,
    mut loads: impl FnMut(&[Bind]) -> Option<bool>,
) -> Verdict {
    match loads(&base) {
        Some(true) => {}
        Some(false) => return Verdict::Foreign,
        None => {
            return Verdict::Settled {
                kept: base,
                rejected: candidates,
            };
        }
    }
    let mut kept = base;
    let mut rejected = Vec::new();
    for candidate in candidates {
        kept.push(candidate);
        if loads(&kept) != Some(true) {
            rejected.push(kept.pop().expect("just pushed"));
        }
    }
    Verdict::Settled { kept, rejected }
}

struct Worker {
    file: PathBuf,
    exe: PathBuf,
    config: PathBuf,
    inbox: mpsc::Receiver<Msg>,
    /// Requests that arrived while waiting for niri.
    backlog: VecDeque<Msg>,
    refused: async_mpsc::UnboundedSender<Vec<Bind>>,
    release: Arc<AtomicBool>,
    /// Whether the event stream of niri is up.
    connected: Arc<AtomicBool>,
    probed: bool,
    /// What the sessions want, minus what niri refused.
    desired: Vec<Bind>,
    /// What niri is known to have loaded.
    good: Vec<Bind>,
    /// The text of the file as last written.
    written: Option<String>,
    last_write: Option<Instant>,
}

impl Worker {
    fn run(mut self) {
        // Binds of sessions that died with the last process must not outlive it.
        if self.file.exists() {
            self.write(&[]);
        }
        loop {
            let Some(msg) = self.backlog.pop_front().or_else(|| self.inbox.recv().ok()) else {
                return;
            };
            match msg {
                Msg::Set(binds, reply) => {
                    let rejected = self.set(binds);
                    let _ = reply.send(rejected);
                }
                Msg::Reloaded { failed } => self.reloaded(failed),
            }
        }
    }

    fn mode(&self) -> Mode {
        if self.release.load(Ordering::Relaxed) {
            Mode::PressRelease
        } else {
            Mode::Tap
        }
    }

    /// Writes the file; `false` when the write failed. Rewriting the same text is skipped, so
    /// niri does not reload for nothing.
    fn write(&mut self, binds: &[Bind]) -> bool {
        let text = kdl::render(binds, &self.exe, self.mode());
        if self.written.as_deref() == Some(&text) {
            return true;
        }
        match super::write_atomic(&self.file, &text) {
            Ok(()) => {
                self.written = Some(text);
                self.last_write = Some(Instant::now());
                true
            }
            Err(e) => {
                log::warn!("cannot write {}: {e}", self.file.display());
                self.written = None;
                false
            }
        }
    }

    /// Whether `niri validate` accepts the config as it is now; `None` when it cannot be run.
    fn validate(&self, config: &Path) -> Option<bool> {
        Command::new("niri")
            .args(["validate", "-c"])
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| log::warn!("cannot run niri validate: {e}"))
            .ok()
            .map(|status| status.success())
    }

    /// Asks niri once whether it accepts release binds (a later version than 26.04 does).
    fn probe(&mut self) {
        if std::mem::replace(&mut self.probed, true) {
            return;
        }
        let probe = Bind {
            app_id: "probe".into(),
            shortcut_id: "probe".into(),
            trigger: Trigger::parse("CTRL+ALT+F35").expect("a valid trigger"),
        };
        let path =
            std::env::temp_dir().join(format!("portal-gpui-probe-{}.kdl", std::process::id()));
        let text = kdl::render(&[probe], &self.exe, Mode::PressRelease);
        let accepted = std::fs::write(&path, text).is_ok() && self.validate(&path) == Some(true);
        let _ = std::fs::remove_file(&path);
        log::info!(
            "niri {} key releases",
            if accepted {
                "reports"
            } else {
                "does not report"
            }
        );
        self.release.store(accepted, Ordering::Relaxed);
    }

    fn included(&self) -> bool {
        kdl::includes_file(&self.config, &self.file)
    }

    fn set(&mut self, binds: Vec<Bind>) -> Vec<Bind> {
        self.probe();
        // Reloads reported for earlier writes say nothing about this one.
        while let Ok(msg) = self.inbox.try_recv() {
            if let Msg::Set(..) = msg {
                self.backlog.push_back(msg);
            }
        }
        let before = self.written.clone();
        if !self.write(&binds) {
            return binds;
        }
        self.desired = binds.clone();
        let unchanged = self.written == before;
        if unchanged || !self.connected.load(Ordering::Relaxed) || !self.included() {
            if !self.included() && !binds.is_empty() {
                log::warn!(
                    "niri's config does not include {}; the shortcuts will not fire",
                    self.file.display()
                );
            }
            self.good = binds;
            return Vec::new();
        }
        let reloaded = self.wait_for_reload();
        log::debug!("niri reported the reload of the bind file: failed = {reloaded:?}");
        match reloaded {
            Some(true) => self.reconcile(),
            _ => {
                self.good = binds;
                Vec::new()
            }
        }
    }

    /// `ConfigLoaded`'s `failed`, or `None` when niri said nothing in time.
    fn wait_for_reload(&mut self) -> Option<bool> {
        let deadline = Instant::now() + RELOAD_WAIT;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            match self.inbox.recv_timeout(left) {
                Ok(Msg::Reloaded { failed }) => return Some(failed),
                Ok(msg) => self.backlog.push_back(msg),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    /// The config does not load with `desired`: find which binds niri refuses and leave the
    /// file with the rest.
    fn reconcile(&mut self) -> Vec<Bind> {
        let desired = std::mem::take(&mut self.desired);
        let (mut base, mut candidates): (Vec<Bind>, Vec<Bind>) =
            desired.iter().cloned().partition(|b| self.good.contains(b));
        if candidates.is_empty() {
            // The failure came on its own: any of the binds may be the cause.
            candidates = std::mem::take(&mut base);
        }
        let config = self.config.clone();
        let verdict = settle(base, candidates, |trial| {
            if self.write(trial) {
                self.validate(&config)
            } else {
                None
            }
        });
        match verdict {
            Verdict::Foreign => {
                self.write(&desired);
                self.desired = desired;
                Vec::new()
            }
            Verdict::Settled { kept, rejected } => {
                self.write(&kept);
                self.desired = kept.clone();
                self.good = kept;
                rejected
            }
        }
    }

    /// A reload failed without a request waiting: the user's edit, or a bind that clashes
    /// with it.
    fn reloaded(&mut self, failed: bool) {
        let settling = self.last_write.is_some_and(|t| t.elapsed() < SETTLE);
        if !failed || settling || self.desired.is_empty() || !self.included() {
            return;
        }
        if self.validate(&self.config) == Some(true) {
            return;
        }
        let rejected = self.reconcile();
        if !rejected.is_empty() {
            let _ = self.refused.unbounded_send(rejected);
        }
    }
}

/// Follows niri's event stream for its config reloads, reconnecting if niri restarts.
fn watch(messages: mpsc::Sender<Msg>, connected: Arc<AtomicBool>) {
    let Some(socket) = std::env::var_os("NIRI_SOCKET") else {
        log::info!("NIRI_SOCKET is not set: shortcut binds are written without checking them");
        return;
    };
    std::thread::spawn(move || {
        loop {
            if let Err(e) = follow(Path::new(&socket), &messages, &connected) {
                log::debug!("niri event stream ended: {e}");
            }
            connected.store(false, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

fn follow(
    socket: &Path,
    messages: &mpsc::Sender<Msg>,
    connected: &AtomicBool,
) -> std::io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(b"\"EventStream\"\n")?;
    let mut lines = BufReader::new(stream).lines();
    let reply = lines
        .next()
        .ok_or_else(|| std::io::Error::other("no reply"))??;
    if !reply.contains("Ok") {
        return Err(std::io::Error::other(format!(
            "niri refused the event stream: {reply}"
        )));
    }
    connected.store(true, Ordering::Relaxed);
    for line in lines {
        if let Some(failed) = config_loaded(&line?)
            && messages.send(Msg::Reloaded { failed }).is_err()
        {
            return Ok(());
        }
    }
    Ok(())
}

/// `failed` of a `ConfigLoaded` event line; `None` for any other event.
fn config_loaded(line: &str) -> Option<bool> {
    let event: serde_json::Value = serde_json::from_str(line).ok()?;
    event.get("ConfigLoaded")?.get("failed")?.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind(id: &str, trigger: &str) -> Bind {
        bind_of("org.example.App", id, trigger)
    }

    fn bind_of(app: &str, id: &str, trigger: &str) -> Bind {
        Bind {
            app_id: app.into(),
            shortcut_id: id.into(),
            trigger: Trigger::parse(trigger).unwrap(),
        }
    }

    #[test]
    fn the_event_stream_line_is_read() {
        assert_eq!(
            config_loaded(r#"{"ConfigLoaded":{"failed":true}}"#),
            Some(true)
        );
        assert_eq!(
            config_loaded(r#"{"ConfigLoaded":{"failed":false}}"#),
            Some(false)
        );
        assert_eq!(config_loaded(r#"{"WindowsChanged":{"windows":[]}}"#), None);
        assert_eq!(config_loaded("not json"), None);
    }

    #[test]
    fn a_taken_key_goes_to_the_first_shortcut() {
        let (kept, lost) = dedupe(vec![
            bind_of("a", "one", "CTRL+x"),
            bind_of("b", "two", "CTRL+x"),
            bind_of("b", "three", "ctrl+y"),
        ]);
        assert_eq!(
            kept,
            [
                bind_of("a", "one", "CTRL+x"),
                bind_of("b", "three", "CTRL+y")
            ]
        );
        assert_eq!(lost, [bind_of("b", "two", "CTRL+x")]);
    }

    #[test]
    fn two_sessions_of_one_shortcut_share_the_bind() {
        let (kept, lost) = dedupe(vec![bind("one", "CTRL+x"), bind("one", "CTRL+x")]);
        assert_eq!(kept.len(), 1);
        assert!(lost.is_empty());
    }

    /// A niri that refuses `bad` and nothing else.
    fn refusing(bad: Bind) -> impl FnMut(&[Bind]) -> Option<bool> {
        move |binds| Some(!binds.contains(&bad))
    }

    #[test]
    fn only_the_refused_bind_is_rolled_back() {
        let good = vec![bind("keep", "CTRL+1")];
        let new = vec![bind("bad", "CTRL+2"), bind("fine", "CTRL+3")];
        assert_eq!(
            settle(good, new, refusing(bind("bad", "CTRL+2"))),
            Verdict::Settled {
                kept: vec![bind("keep", "CTRL+1"), bind("fine", "CTRL+3")],
                rejected: vec![bind("bad", "CTRL+2")],
            }
        );
    }

    #[test]
    fn a_failure_that_is_not_ours_rolls_nothing_back() {
        let verdict = settle(Vec::new(), vec![bind("a", "CTRL+1")], |_| Some(false));
        assert_eq!(verdict, Verdict::Foreign);
    }

    #[test]
    fn without_niri_to_ask_nothing_new_is_trusted() {
        let verdict = settle(
            vec![bind("old", "CTRL+1")],
            vec![bind("new", "CTRL+2")],
            |_| None,
        );
        assert_eq!(
            verdict,
            Verdict::Settled {
                kept: vec![bind("old", "CTRL+1")],
                rejected: vec![bind("new", "CTRL+2")],
            }
        );
    }
}
