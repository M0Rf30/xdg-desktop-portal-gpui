//! The part sway and Hyprland share: binds made over the compositor's IPC, with nothing on
//! disk.
//!
//! Such a bind lives in the compositor's memory, so it disappears when the compositor
//! reloads its config. [`Engine`] is the state machine that copes with that: it knows which
//! binds it made ([`Engine::set`] adds and removes the difference to the list the sessions
//! want) and re-makes them after a reload ([`Engine::reload`]). What a bind looks like on
//! the wire, and how a refusal is told, is the compositor's [`Binds`]. [`start`] runs an
//! engine on a worker thread so the async portal never waits for a socket, together with a
//! watcher thread that reports the reloads.

use std::{collections::VecDeque, sync::mpsc};

use futures::channel::{mpsc as async_mpsc, oneshot};

use super::Bind;

/// What one compositor can do with a bind.
pub trait Binds: Send + 'static {
    /// Called before a round of changes, to learn what the user's own config binds.
    fn prepare(&mut self) {}

    /// Makes `bind` known to the compositor. The error says why it was refused: an
    /// unknown key, a key the user's config already binds, a compositor that cannot be
    /// reached.
    fn bind(&mut self, bind: &Bind) -> Result<(), String>;

    /// Takes `bind` back. A bind that is already gone is not an error.
    fn unbind(&mut self, bind: &Bind);
}

/// Keeps the compositor's binds in step with what the sessions want.
pub struct Engine<B> {
    binds: B,
    /// What the compositor is known to have, from this engine.
    applied: Vec<Bind>,
    /// What the sessions want, minus what the compositor refused.
    desired: Vec<Bind>,
}

impl<B: Binds> Engine<B> {
    pub fn new(binds: B) -> Self {
        Self {
            binds,
            applied: Vec::new(),
            desired: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn binds_mut(&mut self) -> &mut B {
        &mut self.binds
    }

    /// Makes `wanted` the complete set of binds; returns those the compositor refused.
    pub fn set(&mut self, wanted: Vec<Bind>) -> Vec<Bind> {
        self.binds.prepare();
        let applied = std::mem::take(&mut self.applied);
        let (keep, stale): (Vec<Bind>, Vec<Bind>) =
            applied.into_iter().partition(|b| wanted.contains(b));
        for bind in &stale {
            self.binds.unbind(bind);
        }
        self.applied = keep;
        let refused = self.bind_missing(&wanted);
        self.desired = wanted
            .into_iter()
            .filter(|b| !refused.contains(b))
            .collect();
        refused
    }

    /// The compositor dropped its runtime binds (a config reload, a restart): makes the
    /// ones still wanted again, and returns those it refuses now, for instance because the
    /// edited config binds the same key.
    pub fn reload(&mut self) -> Vec<Bind> {
        self.applied.clear();
        if self.desired.is_empty() {
            return Vec::new();
        }
        self.binds.prepare();
        let wanted = self.desired.clone();
        let refused = self.bind_missing(&wanted);
        self.desired.retain(|b| !refused.contains(b));
        refused
    }

    /// Binds what `wanted` has beyond `applied`; returns the refused.
    fn bind_missing(&mut self, wanted: &[Bind]) -> Vec<Bind> {
        let mut refused = Vec::new();
        for bind in wanted {
            if self.applied.contains(bind) {
                continue;
            }
            match self.binds.bind(bind) {
                Ok(()) => self.applied.push(bind.clone()),
                Err(reason) => {
                    log::warn!(
                        "cannot bind {} for {} of {}: {reason}",
                        bind.trigger.xdg(),
                        bind.shortcut_id,
                        bind.app_id
                    );
                    refused.push(bind.clone());
                }
            }
        }
        refused
    }
}

pub enum Msg {
    Set(Vec<Bind>, oneshot::Sender<Vec<Bind>>),
    /// The compositor reloaded its config or came back: its runtime binds are gone.
    Reloaded,
}

/// The handle to the worker thread of a runtime backend.
pub struct Runtime {
    messages: mpsc::Sender<Msg>,
}

impl Runtime {
    /// Makes `binds` the complete set the compositor has; returns those it refused.
    /// Everything is refused when the worker is gone, since nothing can be bound then.
    pub async fn set(&self, binds: Vec<Bind>) -> Vec<Bind> {
        let (reply, answer) = oneshot::channel();
        if self.messages.send(Msg::Set(binds.clone(), reply)).is_err() {
            return binds;
        }
        answer.await.unwrap_or(binds)
    }
}

/// Runs an [`Engine`] over `binds` on a worker thread. `watch` gets the sender it reports
/// reloads on ([`Msg::Reloaded`]); it spawns its own thread. The receiver yields binds the
/// compositor refused after a reload, when no [`Runtime::set`] was waiting for the answer.
pub fn start<B: Binds>(
    binds: B,
    watch: impl FnOnce(mpsc::Sender<Msg>),
) -> (Runtime, async_mpsc::UnboundedReceiver<Vec<Bind>>) {
    let (messages, inbox) = mpsc::channel();
    let (refused, late) = async_mpsc::unbounded();
    watch(messages.clone());
    std::thread::spawn(move || work(Engine::new(binds), inbox, refused));
    (Runtime { messages }, late)
}

fn work<B: Binds>(
    mut engine: Engine<B>,
    inbox: mpsc::Receiver<Msg>,
    refused: async_mpsc::UnboundedSender<Vec<Bind>>,
) {
    let mut backlog = VecDeque::new();
    loop {
        let Some(msg) = backlog.pop_front().or_else(|| inbox.recv().ok()) else {
            return;
        };
        match msg {
            Msg::Set(binds, reply) => {
                let _ = reply.send(engine.set(binds));
            }
            Msg::Reloaded => {
                // A reload is often reported more than once; one re-bind covers them all.
                while let Ok(next) = inbox.try_recv() {
                    if let Msg::Set(..) = next {
                        backlog.push_back(next);
                    }
                }
                let rejected = engine.reload();
                if !rejected.is_empty() {
                    let _ = refused.unbounded_send(rejected);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shortcuts::trigger::Trigger;

    fn bind(id: &str, trigger: &str) -> Bind {
        Bind {
            app_id: "org.example.App".into(),
            shortcut_id: id.into(),
            trigger: Trigger::parse(trigger).unwrap(),
        }
    }

    /// A compositor that keeps a list of binds and refuses the shortcut ids in `refuses`.
    #[derive(Default)]
    struct Fake {
        live: Vec<Bind>,
        refuses: Vec<String>,
        log: Vec<String>,
    }

    impl Binds for Fake {
        fn prepare(&mut self) {
            self.log.push("prepare".into());
        }

        fn bind(&mut self, bind: &Bind) -> Result<(), String> {
            self.log.push(format!("bind {}", bind.shortcut_id));
            if self.refuses.contains(&bind.shortcut_id) {
                return Err("refused".into());
            }
            self.live.push(bind.clone());
            Ok(())
        }

        fn unbind(&mut self, bind: &Bind) {
            self.log.push(format!("unbind {}", bind.shortcut_id));
            self.live.retain(|b| b != bind);
        }
    }

    impl Engine<Fake> {
        fn calls(&mut self) -> Vec<String> {
            std::mem::take(&mut self.binds.log)
                .into_iter()
                .filter(|c| c != "prepare")
                .collect()
        }
    }

    fn ids(binds: &[Bind]) -> Vec<&str> {
        binds.iter().map(|b| b.shortcut_id.as_str()).collect()
    }

    #[test]
    fn only_the_difference_reaches_the_compositor() {
        let mut engine = Engine::new(Fake::default());
        assert!(
            engine
                .set(vec![bind("a", "CTRL+1"), bind("b", "CTRL+2")])
                .is_empty()
        );
        assert_eq!(engine.calls(), ["bind a", "bind b"]);
        let refused = engine.set(vec![bind("b", "CTRL+2"), bind("c", "CTRL+3")]);
        assert!(refused.is_empty());
        assert_eq!(engine.calls(), ["unbind a", "bind c"]);
        assert_eq!(ids(&engine.binds.live), ["b", "c"]);
        // The same list again changes nothing.
        engine.set(vec![bind("b", "CTRL+2"), bind("c", "CTRL+3")]);
        assert!(engine.calls().is_empty());
    }

    #[test]
    fn a_shortcut_that_changed_key_is_rebound() {
        let mut engine = Engine::new(Fake::default());
        engine.set(vec![bind("a", "CTRL+1")]);
        engine.calls();
        engine.set(vec![bind("a", "CTRL+9")]);
        assert_eq!(engine.calls(), ["unbind a", "bind a"]);
        assert_eq!(engine.binds.live, [bind("a", "CTRL+9")]);
    }

    #[test]
    fn refused_binds_are_reported_and_not_kept() {
        let mut engine = Engine::new(Fake {
            refuses: vec!["bad".into()],
            ..Fake::default()
        });
        let refused = engine.set(vec![bind("ok", "CTRL+1"), bind("bad", "CTRL+2")]);
        assert_eq!(refused, [bind("bad", "CTRL+2")]);
        assert_eq!(ids(&engine.binds.live), ["ok"]);
        assert_eq!(engine.desired, [bind("ok", "CTRL+1")]);
    }

    #[test]
    fn a_refused_bind_is_tried_again_when_the_list_is_set_again() {
        let mut engine = Engine::new(Fake {
            refuses: vec!["bad".into()],
            ..Fake::default()
        });
        engine.set(vec![bind("bad", "CTRL+2")]);
        engine.binds.refuses.clear();
        assert!(engine.set(vec![bind("bad", "CTRL+2")]).is_empty());
        assert_eq!(ids(&engine.binds.live), ["bad"]);
    }

    #[test]
    fn a_reload_binds_everything_again() {
        let mut engine = Engine::new(Fake::default());
        engine.set(vec![bind("a", "CTRL+1"), bind("b", "CTRL+2")]);
        engine.calls();
        // The compositor forgot its runtime binds.
        engine.binds.live.clear();
        assert!(engine.reload().is_empty());
        assert_eq!(engine.calls(), ["bind a", "bind b"]);
        assert_eq!(ids(&engine.binds.live), ["a", "b"]);
    }

    #[test]
    fn a_reload_reports_binds_the_new_config_clashes_with() {
        let mut engine = Engine::new(Fake::default());
        engine.set(vec![bind("a", "CTRL+1"), bind("b", "CTRL+2")]);
        engine.binds.live.clear();
        // The user's edited config now binds the key of `b`.
        engine.binds.refuses.push("b".into());
        assert_eq!(engine.reload(), [bind("b", "CTRL+2")]);
        assert_eq!(ids(&engine.binds.live), ["a"]);
        // A second reload does not ask for it again, nor report it again.
        engine.binds.live.clear();
        engine.calls();
        assert!(engine.reload().is_empty());
        assert_eq!(engine.calls(), ["bind a"]);
    }

    #[test]
    fn a_reload_with_nothing_bound_does_not_touch_the_compositor() {
        let mut engine = Engine::new(Fake::default());
        assert!(engine.reload().is_empty());
        assert!(engine.binds.log.is_empty());
    }

    #[test]
    fn binds_made_after_a_reload_are_not_duplicated() {
        let mut engine = Engine::new(Fake::default());
        engine.set(vec![bind("a", "CTRL+1")]);
        engine.binds.live.clear();
        engine.reload();
        engine.calls();
        engine.set(vec![bind("a", "CTRL+1"), bind("b", "CTRL+2")]);
        assert_eq!(engine.calls(), ["bind b"]);
    }

    #[test]
    fn the_worker_answers_requests_and_reports_late_refusals() {
        use futures::{StreamExt, executor::block_on};
        let fake = Fake {
            refuses: vec!["late".into()],
            ..Fake::default()
        };
        let mut sender = None;
        let (runtime, mut late) = start(
            // `late` is refused only once the compositor has reloaded.
            Gate { fake, rounds: 0 },
            |messages| sender = Some(messages),
        );
        let refused = block_on(runtime.set(vec![bind("late", "CTRL+1"), bind("x", "CTRL+2")]));
        assert!(refused.is_empty());
        sender.expect("a watcher").send(Msg::Reloaded).unwrap();
        let rejected = block_on(late.next()).expect("a late refusal");
        assert_eq!(rejected, [bind("late", "CTRL+1")]);
    }

    /// Accepts everything in its first round (the request), then behaves like `fake`.
    struct Gate {
        fake: Fake,
        rounds: u32,
    }

    impl Binds for Gate {
        fn prepare(&mut self) {
            self.rounds += 1;
        }

        fn bind(&mut self, bind: &Bind) -> Result<(), String> {
            if self.rounds > 1 {
                self.fake.bind(bind)
            } else {
                Ok(())
            }
        }

        fn unbind(&mut self, bind: &Bind) {
            self.fake.unbind(bind);
        }
    }
}
