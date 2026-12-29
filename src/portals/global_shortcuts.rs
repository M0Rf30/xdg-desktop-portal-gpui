//! `org.freedesktop.impl.portal.GlobalShortcuts`: lets applications react to keys while
//! another window has the focus.
//!
//! No Wayland protocol grabs keys for an application, so the shortcuts are binds the
//! compositor makes: a file niri includes, or binds sent at run time to sway and Hyprland
//! (see [`crate::shortcuts`]). On any other compositor there is nothing to bind with, and
//! `CreateSession` fails, which is what an application expects from a portal that cannot do
//! this and makes it fall back to its own key handling. A session owns the shortcuts its
//! application bound; the compositor holds the binds of the live sessions and nothing else,
//! so closing a session releases its keys. `BindShortcuts` asks the user for the keys with a dialog, only for
//! shortcut ids the application has not bound before; the choices are remembered per
//! application, so the next session binds them again without a dialog. `ConfigureShortcuts`
//! reopens the dialog for all of them.
//!
//! When a bind fires, the process the compositor spawns calls [`Activation`], which emits `Activated`
//! and `Deactivated` on the portal interface.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::Instant,
};

use futures::{StreamExt, executor::block_on};
use gpui::{
    ClipboardItem, Context, FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyBinding,
    KeyDownEvent, ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Window, actions, div, prelude::FluentBuilder,
};
use zbus::{
    Connection, ObjectPath, ObjectServer, OwnedObjectPath, OwnedVariant, Variant, message::Header,
    object_server::SignalEmitter,
};

use crate::{
    OBJECT_PATH,
    bridge::{Ui, unblock},
    desktop::{self, AppInfo},
    dialog::{self, Cancel, Confirm, Reply},
    frontend,
    request::{self, Results},
    shortcuts::{
        self, Bind, Mode,
        activation::{self, Event},
        backend::{Backend, Hint},
        store::{Saved, Store},
        trigger::Trigger,
    },
    theme::Theme,
    widgets::{self, Kind, Mirrored},
};

const VERSION: u32 = 2;

/// Key context of a field that captures the next key combination.
const CAPTURE: &str = "ShortcutCapture";

actions!(global_shortcuts, [StopCapture, ClearTrigger]);

type Dict = HashMap<String, OwnedVariant>;

/// `(id, properties)` as the interface sends and receives shortcuts.
type Listed = (String, Dict);

/// Timestamps of the signals count from the start of the portal; the spec leaves the base open.
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

// State

/// One shortcut of a session.
#[derive(Clone, Debug, PartialEq)]
struct Shortcut {
    id: String,
    description: String,
    trigger: Option<Trigger>,
    /// The compositor has the bind and applications will hear about it.
    bound: bool,
    /// The compositor rejected the bind; it is not retried until the user binds again.
    refused: bool,
}

impl Shortcut {
    fn new(id: &str, description: &str, trigger: Option<Trigger>) -> Self {
        Self {
            id: id.to_owned(),
            description: if description.is_empty() {
                id
            } else {
                description
            }
            .to_owned(),
            trigger,
            bound: false,
            refused: false,
        }
    }

    /// The shortcut as the interface lists it, or `None` while it is not bound. The spec has
    /// only bound shortcuts in the results, each with its `trigger_description`; clients such
    /// as ashpd fail to read the whole list when one lacks it.
    fn listed(&self) -> Option<Listed> {
        let trigger = self.trigger.as_ref().filter(|_| self.bound)?;
        let text =
            |s: &str| -> OwnedVariant { Variant::from(s.to_owned()).try_into().expect("a string") };
        let mut properties = Dict::new();
        properties.insert("description".into(), text(&self.description));
        properties.insert("trigger_description".into(), text(&trigger.label()));
        Some((self.id.clone(), properties))
    }
}

struct SessionState {
    app_id: String,
    shortcuts: Vec<Shortcut>,
    /// `BindShortcuts` has run, so `ListShortcuts` reports this session's shortcuts, not
    /// the saved ones.
    bound_once: bool,
    /// A configuration dialog is open.
    configuring: bool,
}

struct Shared {
    ui: Ui,
    /// In the order the sessions were created, which decides who keeps a contested key.
    sessions: Mutex<Vec<(OwnedObjectPath, SessionState)>>,
    store: Store,
    backend: Backend,
    /// Serializes updates of the binds.
    sync: futures::lock::Mutex<()>,
    /// Set by the first call, for signals that come from the background.
    connection: OnceLock<Connection>,
}

type Changes = HashMap<OwnedObjectPath, Vec<(String, bool)>>;

impl Shared {
    fn sessions(&self) -> std::sync::MutexGuard<'_, Vec<(OwnedObjectPath, SessionState)>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn with_session<T>(
        &self,
        handle: &OwnedObjectPath,
        f: impl FnOnce(&mut SessionState) -> T,
    ) -> Option<T> {
        let mut sessions = self.sessions();
        sessions
            .iter_mut()
            .find(|(h, _)| h == handle)
            .map(|(_, s)| f(s))
    }

    fn bound_state(&self) -> Changes {
        self.sessions()
            .iter()
            .map(|(handle, s)| {
                let state = s
                    .shortcuts
                    .iter()
                    .map(|c| (c.id.clone(), c.bound))
                    .collect();
                (handle.clone(), state)
            })
            .collect()
    }

    /// Marks the shortcut behind `bind` as `bound`, or refused by the compositor.
    fn mark(&self, binds: &[Bind], bound: bool, refused: bool) {
        for (_, session) in self.sessions().iter_mut() {
            for shortcut in &mut session.shortcuts {
                let hit = binds.iter().any(|b| {
                    b.app_id == session.app_id
                        && b.shortcut_id == shortcut.id
                        && Some(&b.trigger) == shortcut.trigger.as_ref()
                });
                if hit {
                    shortcut.bound = bound;
                    shortcut.refused |= refused;
                }
            }
        }
    }

    /// Puts the binds of every live session into the compositor. Sessions other than `except` (whose
    /// own request reports the outcome) hear of shortcuts that lost their key meanwhile.
    async fn apply(&self, except: Option<&OwnedObjectPath>) {
        let _guard = self.sync.lock().await;
        // Before the loop below optimistically marks every wanted shortcut bound.
        let before = self.bound_state();
        let wanted: Vec<Bind> = {
            let mut sessions = self.sessions();
            let mut wanted = Vec::new();
            for (_, session) in sessions.iter_mut() {
                for shortcut in &mut session.shortcuts {
                    shortcut.bound = false;
                    if let (Some(trigger), false) = (&shortcut.trigger, shortcut.refused) {
                        shortcut.bound = true;
                        wanted.push(Bind {
                            app_id: session.app_id.clone(),
                            shortcut_id: shortcut.id.clone(),
                            trigger: trigger.clone(),
                        });
                    }
                }
            }
            wanted
        };
        let (binds, lost) = shortcuts::dedupe(wanted);
        self.mark(&lost, false, false);
        let refused = self.backend.set(binds).await;
        self.mark(&refused, false, true);
        if !refused.is_empty() {
            log::warn!(
                "{} refused {} shortcut bind(s)",
                self.backend.compositor().name(),
                refused.len()
            );
        }
        let after = self.bound_state();
        self.announce(&before, &after, except).await;
    }

    /// Emits `ShortcutsChanged` for the sessions whose bound shortcuts differ.
    async fn announce(&self, before: &Changes, after: &Changes, except: Option<&OwnedObjectPath>) {
        let changed: Vec<OwnedObjectPath> = after
            .iter()
            .filter(|(handle, state)| {
                Some(*handle) != except && before.get(*handle) != Some(*state)
            })
            .map(|(handle, _)| handle.clone())
            .collect();
        for handle in changed {
            self.changed(&handle).await;
        }
    }

    /// Tells the session's application that its shortcuts are now as listed.
    async fn changed(&self, handle: &OwnedObjectPath) {
        let Some(connection) = self.connection.get() else {
            return;
        };
        let Some(listed) = self.with_session(handle, |s| {
            s.shortcuts
                .iter()
                .filter_map(Shortcut::listed)
                .collect::<Vec<_>>()
        }) else {
            return;
        };
        match SignalEmitter::new(connection, OBJECT_PATH) {
            Ok(emitter) => {
                if let Err(e) = Portal::shortcuts_changed(&emitter, handle.as_ref(), listed).await {
                    log::warn!("cannot emit ShortcutsChanged: {e}");
                }
            }
            Err(e) => log::warn!("cannot emit ShortcutsChanged: {e}"),
        }
    }

    /// The compositor refused binds on its own, after the request that made them was
    /// answered.
    async fn refused_later(&self, binds: Vec<Bind>) {
        let _guard = self.sync.lock().await;
        let before = self.bound_state();
        self.mark(&binds, false, true);
        let after = self.bound_state();
        self.announce(&before, &after, None).await;
    }

    /// A bind fired: tells every session of the application that has the shortcut.
    async fn fire(
        &self,
        connection: &Connection,
        app_id: &str,
        shortcut_id: &str,
        event: Event,
        token: &str,
    ) {
        let (app, shortcut) = (
            self.backend.decode(app_id),
            self.backend.decode(shortcut_id),
        );
        let (app_id, shortcut_id) = (&*app, &*shortcut);
        let targets: Vec<OwnedObjectPath> = self
            .sessions()
            .iter()
            .filter(|(_, s)| {
                s.app_id == app_id && s.shortcuts.iter().any(|c| c.id == shortcut_id && c.bound)
            })
            .map(|(handle, _)| handle.clone())
            .collect();
        if targets.is_empty() {
            log::debug!("{app_id} {shortcut_id}: no live session has this shortcut");
            return;
        }
        let emitter = match SignalEmitter::new(connection, OBJECT_PATH) {
            Ok(emitter) => emitter,
            Err(e) => return log::warn!("cannot emit the shortcut signal: {e}"),
        };
        let options = || {
            let mut options = Dict::new();
            if !token.is_empty() {
                options.insert(
                    "activation_token".into(),
                    Variant::from(token.to_owned())
                        .try_into()
                        .expect("a string"),
                );
            }
            options
        };
        let timestamp = START.elapsed().as_millis() as u64;
        // Without release binds a press is all the compositor tells, so the key goes up at
        // once.
        let tap = self.backend.mode() == Mode::Tap;
        for handle in targets {
            let path = handle.as_ref();
            let result = match event {
                Event::Activate => {
                    let activated = Portal::activated(
                        &emitter,
                        path.clone(),
                        shortcut_id,
                        timestamp,
                        options(),
                    )
                    .await;
                    if tap && activated.is_ok() {
                        Portal::deactivated(&emitter, path, shortcut_id, timestamp, options()).await
                    } else {
                        activated
                    }
                }
                Event::Deactivate => {
                    Portal::deactivated(&emitter, path, shortcut_id, timestamp, options()).await
                }
            };
            if let Err(e) = result {
                log::warn!("cannot emit the signal for {shortcut_id}: {e}");
            }
        }
    }
}

// The portal

pub struct Portal {
    shared: Arc<Shared>,
}

/// The private interface the bind processes call.
pub struct Activation {
    shared: Arc<Shared>,
}

/// The two objects that share the sessions: the portal interface, and the one the binds
/// call.
pub fn pair(ui: Ui) -> (Portal, Activation) {
    LazyLock::force(&START);
    ui.run(bind_keys);
    let (backend, late) = Backend::start();
    if backend.available() {
        log::info!(
            "global shortcuts are bound on {}",
            backend.compositor().name()
        );
    } else {
        log::info!(
            "global shortcuts are not available on {}: it has no backend for binding keys",
            backend.compositor().name()
        );
    }
    let shared = Arc::new(Shared {
        ui,
        sessions: Mutex::new(Vec::new()),
        store: Store::new(Store::default_path()),
        backend,
        sync: futures::lock::Mutex::new(()),
        connection: OnceLock::new(),
    });
    let background = shared.clone();
    std::thread::spawn(move || {
        block_on(async move {
            let mut late = late;
            while let Some(binds) = late.next().await {
                background.refused_later(binds).await;
            }
        })
    });
    (
        Portal {
            shared: shared.clone(),
        },
        Activation { shared },
    )
}

/// Escape stops capturing and Backspace or Delete clears the key, in a field that is
/// capturing; elsewhere in the dialog Escape cancels it.
fn bind_keys(cx: &mut gpui::App) {
    cx.bind_keys([
        KeyBinding::new("escape", StopCapture, Some(CAPTURE)),
        KeyBinding::new("backspace", ClearTrigger, Some(CAPTURE)),
        KeyBinding::new("delete", ClearTrigger, Some(CAPTURE)),
    ]);
}

/// What the dialog shows for one shortcut.
#[derive(Clone)]
struct Row {
    id: String,
    description: String,
    trigger: Option<Trigger>,
}

fn string(dict: &Dict, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
}

/// A shortcut the application asked for: its description and the key it would like.
struct Requested {
    id: String,
    description: String,
    preferred: Option<Trigger>,
}

fn requested(shortcuts: Vec<Listed>) -> Vec<Requested> {
    shortcuts
        .into_iter()
        .map(|(id, properties)| Requested {
            description: string(&properties, "description").unwrap_or_default(),
            preferred: string(&properties, "preferred_trigger").and_then(|text| {
                let parsed = Trigger::parse(&text);
                if parsed.is_none() && !text.is_empty() {
                    log::debug!("{id}: cannot read the preferred trigger {text:?}");
                }
                // The capture field refuses a plain typing key, so the prefill must too.
                parsed.filter(Trigger::can_stand_alone)
            }),
            id,
        })
        .collect()
}

/// The results of `BindShortcuts` and `ListShortcuts`: the bound ones of `shortcuts`.
fn listing(shortcuts: &[Shortcut]) -> Results {
    let listed: Vec<Listed> = shortcuts.iter().filter_map(Shortcut::listed).collect();
    let mut results = Results::new();
    results.insert(
        "shortcuts".into(),
        Variant::from(listed).try_into().expect("an array"),
    );
    results
}

impl Portal {
    /// Shows the key assignment dialog for `rows`, a child of `parent_window`; `None` when the
    /// user cancelled it.
    async fn ask(
        &self,
        app_id: &str,
        parent_window: &str,
        rows: Vec<Row>,
        configure: bool,
    ) -> Result<Option<Vec<Option<Trigger>>>, dialog::Unavailable> {
        let shared = self.shared.clone();
        let app_id = app_id.to_owned();
        // Desktop files and the icon theme are read from disk: not on the bus thread.
        let (app, hint) = unblock(move || {
            let app = (!app_id.is_empty()).then(|| desktop::app_info(&app_id));
            (app, shared.backend.hint())
        })
        .await;
        let height =
            (250.0 + 56.0 * rows.len() as f32 + hint.as_ref().map_or(0.0, Hint::height)).min(640.0);
        let title = rust_i18n::t!("global_shortcuts.window_title").into_owned();
        dialog::show(
            &self.shared.ui,
            dialog::Options::new(title, 560.0, height)
                .resizable()
                .parent(parent_window),
            move |reply, window, cx| Binder::new(app, rows, hint, configure, reply, window, cx),
        )
        .await
    }

    /// Stores what was chosen so the next session binds it without asking.
    async fn remember(&self, app_id: &str, rows: &[Shortcut]) {
        let entries: Vec<(String, Saved)> = rows
            .iter()
            .map(|s| (s.id.clone(), Saved::new(&s.description, s.trigger.as_ref())))
            .collect();
        let shared = self.shared.clone();
        let app_id = app_id.to_owned();
        let saved = unblock(move || shared.store.remember(&app_id, entries)).await;
        if let Err(e) = saved {
            log::warn!("cannot remember the shortcuts: {e}");
        }
    }

    /// Sets `shortcuts` on the session, replacing those with the same id, and marks them
    /// bound. `None` when the session is gone.
    fn adopt(&self, handle: &OwnedObjectPath, shortcuts: &[Shortcut]) -> Option<()> {
        self.shared.with_session(handle, |session| {
            for new in shortcuts {
                match session.shortcuts.iter_mut().find(|c| c.id == new.id) {
                    Some(old) => *old = new.clone(),
                    None => session.shortcuts.push(new.clone()),
                }
            }
            session.bound_once = true;
        })
    }

    /// The listed state of the shortcuts with `ids` after binding.
    fn current(&self, handle: &OwnedObjectPath, ids: &[String]) -> Vec<Shortcut> {
        self.shared
            .with_session(handle, |s| {
                s.shortcuts
                    .iter()
                    .filter(|c| ids.contains(&c.id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.GlobalShortcuts")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }

    #[zbus(out_args("response", "results"))]
    async fn create_session(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        _options: Dict,
    ) -> (u32, Results) {
        let _ = self.shared.connection.set(connection.clone());
        if !self.shared.backend.available() {
            log::warn!(
                "{app_id} asked for global shortcuts, which cannot be bound on {}",
                self.shared.backend.compositor().name()
            );
            return request::failed();
        }
        let shared = self.shared.clone();
        let server = connection.object_server().clone();
        let work = async move {
            let object = Session {
                handle: session_handle.clone(),
                shared: shared.clone(),
            };
            match server.at(&session_handle, object).await {
                Ok(None) => {}
                Ok(Some(_)) => {
                    log::warn!("session {session_handle} already exists");
                    return request::failed();
                }
                Err(e) => {
                    log::warn!("cannot export session {session_handle}: {e}");
                    return request::failed();
                }
            }
            shared.sessions().push((
                session_handle.clone(),
                SessionState {
                    app_id,
                    shortcuts: Vec::new(),
                    bound_once: false,
                    configuring: false,
                },
            ));
            frontend::owns(
                connection,
                &header,
                &session_handle,
                frontend::Kind::Session,
            )
            .await;
            (request::SUCCESS, Results::new())
        };
        request::run(connection, handle, work).await
    }

    #[zbus(out_args("response", "results"))]
    async fn bind_shortcuts(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        shortcuts: Vec<Listed>,
        parent_window: String,
        _options: Dict,
    ) -> (u32, Results) {
        let work = async {
            let Some(app_id) = self
                .shared
                .with_session(&session_handle, |s| s.app_id.clone())
            else {
                log::warn!("shortcuts bound on unknown session {session_handle}");
                return request::failed();
            };
            let wanted = requested(shortcuts);
            let saved = {
                let shared = self.shared.clone();
                let app_id = app_id.clone();
                unblock(move || shared.store.app(&app_id)).await
            };
            let (chosen, unknown) = resolve(&wanted, &saved);
            let mut chosen = chosen;
            if !unknown.is_empty() {
                let rows = unknown.iter().map(|r| Row {
                    id: r.id.clone(),
                    description: r.description.clone(),
                    trigger: r.preferred.clone(),
                });
                let asked = self
                    .ask(&app_id, &parent_window, rows.collect(), false)
                    .await;
                let answers = match dialog::answered(asked) {
                    Ok(answers) => answers,
                    Err(response) => return response,
                };
                for (r, trigger) in unknown.iter().zip(answers) {
                    chosen.insert(r.id.clone(), trigger);
                }
            }
            let shortcuts: Vec<Shortcut> = wanted
                .iter()
                .map(|r| Shortcut::new(&r.id, &r.description, chosen.get(&r.id).cloned().flatten()))
                .collect();
            let ids: Vec<String> = wanted.into_iter().map(|r| r.id).collect();
            // Adopting and applying must not be dropped halfway when the request is closed: the
            // state would then disagree with the compositor. So they run on their own thread.
            let (tx, rx) = futures::channel::oneshot::channel();
            let portal = Portal {
                shared: self.shared.clone(),
            };
            let handle = session_handle.clone();
            std::thread::spawn(move || {
                let done = block_on(async {
                    portal.remember(&app_id, &shortcuts).await;
                    portal.adopt(&handle, &shortcuts)?;
                    portal.shared.apply(Some(&handle)).await;
                    Some(portal.current(&handle, &ids))
                });
                let _ = tx.send(done);
            });
            match rx.await {
                Ok(Some(current)) => (request::SUCCESS, listing(&current)),
                _ => request::failed(),
            }
        };
        request::run(connection, handle, work).await
    }

    #[zbus(out_args("response", "results"))]
    async fn list_shortcuts(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
    ) -> (u32, Results) {
        let work = async {
            let live = self.shared.with_session(&session_handle, |s| {
                (s.bound_once, s.app_id.clone(), s.shortcuts.clone())
            });
            let Some((bound_once, app_id, shortcuts)) = live else {
                return request::failed();
            };
            if bound_once {
                return (request::SUCCESS, listing(&shortcuts));
            }
            let shared = self.shared.clone();
            let saved = unblock(move || shared.store.app(&app_id)).await;
            let previous: Vec<Shortcut> = saved
                .into_iter()
                .filter_map(|(id, s)| {
                    let trigger = s.trigger()?;
                    let mut shortcut = Shortcut::new(&id, &s.description, Some(trigger));
                    shortcut.bound = true;
                    Some(shortcut)
                })
                .collect();
            (request::SUCCESS, listing(&previous))
        };
        request::run(connection, handle, work).await
    }

    async fn configure_shortcuts(
        &self,
        session_handle: OwnedObjectPath,
        parent_window: String,
        _options: Dict,
    ) {
        let Some((app_id, shortcuts)) = self
            .shared
            .with_session(&session_handle, |s| {
                // Nothing bound yet: confirming an empty dialog would mark the session as bound
                // and hide the saved shortcuts from `ListShortcuts`.
                if s.shortcuts.is_empty() {
                    return None;
                }
                let first = !std::mem::replace(&mut s.configuring, true);
                first.then(|| (s.app_id.clone(), s.shortcuts.clone()))
            })
            .flatten()
        else {
            return;
        };
        // The call has no reply to wait for the dialog with; the dialog outlives it.
        let portal = Portal {
            shared: self.shared.clone(),
        };
        std::thread::spawn(move || {
            block_on(portal.configure(session_handle, app_id, parent_window, shortcuts));
        });
    }

    #[zbus(signal)]
    async fn activated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: Dict,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn deactivated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: Dict,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn shortcuts_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcuts: Vec<Listed>,
    ) -> zbus::Result<()>;
}

impl Portal {
    /// The dialog behind `ConfigureShortcuts`, and what follows an answer.
    async fn configure(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        shortcuts: Vec<Shortcut>,
    ) {
        let rows = shortcuts
            .iter()
            .map(|s| Row {
                id: s.id.clone(),
                description: s.description.clone(),
                trigger: s.trigger.clone(),
            })
            .collect();
        let answers = self.ask(&app_id, &parent_window, rows, true).await;
        self.shared.with_session(&handle, |s| s.configuring = false);
        // There is no response to carry a failure: the dialog that could not open is logged.
        let answers = match answers {
            Ok(Some(answers)) => answers,
            Ok(None) => return,
            Err(e) => {
                log::warn!("{e}");
                return;
            }
        };
        let edited: Vec<Shortcut> = shortcuts
            .iter()
            .zip(answers)
            .map(|(s, trigger)| Shortcut::new(&s.id, &s.description, trigger))
            .collect();
        // Remembered first: the application may have closed the session under the dialog, and
        // the keys chosen are for its next one too.
        self.remember(&app_id, &edited).await;
        if self.adopt(&handle, &edited).is_none() {
            return;
        }
        // The application hears of the result once, below, whether or not the binds changed.
        self.shared.apply(Some(&handle)).await;
        self.shared.changed(&handle).await;
    }
}

/// Splits what an application asks for into the keys it already has (by id, from what the
/// user chose before; a shortcut left unassigned counts) and the ids to ask about.
fn resolve<'a>(
    wanted: &'a [Requested],
    saved: &std::collections::BTreeMap<String, Saved>,
) -> (HashMap<String, Option<Trigger>>, Vec<&'a Requested>) {
    let mut known = HashMap::new();
    let mut unknown = Vec::new();
    for r in wanted {
        match saved.get(&r.id) {
            Some(entry) if entry.trigger.is_none() || entry.trigger().is_some() => {
                known.insert(r.id.clone(), entry.trigger());
            }
            _ => unknown.push(r),
        }
    }
    (known, unknown)
}

// Sessions

/// The `org.freedesktop.impl.portal.Session` object the frontend closes.
struct Session {
    handle: OwnedObjectPath,
    shared: Arc<Shared>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl Session {
    async fn close(&self, #[zbus(object_server)] server: &ObjectServer) {
        frontend::forget(&self.handle);
        self.shared.sessions().retain(|(h, _)| *h != self.handle);
        if let Err(e) = server.remove::<Self, _>(&self.handle).await {
            log::debug!("session {} already gone: {e}", self.handle);
        }
        // The session's keys go back to the compositor's own binds.
        self.shared.apply(None).await;
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[zbus::interface(name = "io.github.M0Rf30.PortalGpui.Shortcuts")]
impl Activation {
    async fn activate(
        &self,
        #[zbus(connection)] connection: &Connection,
        app_id: String,
        shortcut_id: String,
        activation_token: String,
    ) {
        self.shared
            .fire(
                connection,
                &app_id,
                &shortcut_id,
                Event::Activate,
                &activation_token,
            )
            .await;
    }

    async fn deactivate(
        &self,
        #[zbus(connection)] connection: &Connection,
        app_id: String,
        shortcut_id: String,
        activation_token: String,
    ) {
        self.shared
            .fire(
                connection,
                &app_id,
                &shortcut_id,
                Event::Deactivate,
                &activation_token,
            )
            .await;
    }
}

/// Where the activation interface is served.
pub const ACTIVATION_PATH: &str = activation::OBJECT_PATH;

// The dialog

struct RowState {
    id: String,
    description: String,
    trigger: Option<Trigger>,
    capture: FocusHandle,
    /// The last key combination offered would break typing without a modifier.
    needs_modifier: bool,
}

struct Binder {
    focus: FocusHandle,
    app: Option<AppInfo>,
    rows: Vec<RowState>,
    /// What the setup lacks, if anything.
    hint: Option<Hint>,
    configure: bool,
    copied: bool,
    scroll: ScrollHandle,
    reply: Reply<Vec<Option<Trigger>>>,
}

impl Binder {
    fn new(
        app: Option<AppInfo>,
        rows: Vec<Row>,
        hint: Option<Hint>,
        configure: bool,
        reply: Reply<Vec<Option<Trigger>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let rows = rows
            .into_iter()
            .map(|r| RowState {
                id: r.id,
                description: r.description,
                trigger: r.trigger,
                capture: cx.focus_handle(),
                needs_modifier: false,
            })
            .collect();
        Self {
            focus,
            app,
            rows,
            hint,
            configure,
            copied: false,
            scroll: ScrollHandle::new(),
            reply,
        }
    }

    /// The description of the other shortcut on row `i`'s key, if there is one.
    fn clash(&self, i: usize) -> Option<&str> {
        let trigger = self.rows[i].trigger.as_ref()?;
        self.rows
            .iter()
            .enumerate()
            .find(|(j, r)| *j != i && r.trigger.as_ref() == Some(trigger))
            .map(|(_, r)| r.description.as_str())
    }

    fn clashes(&self) -> bool {
        (0..self.rows.len()).any(|i| self.clash(i).is_some())
    }

    fn capture(
        &mut self,
        i: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let press = gpui_platform_linux::last_key_press();
        let Some(trigger) = Trigger::from_press(press, &event.keystroke) else {
            return;
        };
        cx.stop_propagation();
        if trigger.can_stand_alone() {
            let row = &mut self.rows[i];
            row.trigger = Some(trigger);
            row.needs_modifier = false;
            window.focus(&self.focus, cx);
        } else {
            self.rows[i].needs_modifier = true;
        }
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window) {
        if self.clashes() {
            return;
        }
        let answers = self.rows.iter().map(|r| r.trigger.clone()).collect();
        self.reply.send(answers, window);
    }

    fn title(&self) -> SharedString {
        let key = match (&self.app, self.configure) {
            (Some(_), false) => "global_shortcuts.title_app",
            (None, false) => "global_shortcuts.title",
            (Some(_), true) => "global_shortcuts.title_configure_app",
            (None, true) => "global_shortcuts.title_configure",
        };
        let app = self
            .app
            .as_ref()
            .map(|a| a.name.as_str())
            .unwrap_or_default();
        rust_i18n::t!(key, app = app).into_owned().into()
    }
}

impl Render for Binder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let rows = self.rows.iter().enumerate().map(|(i, row)| {
            let capturing = row.capture.is_focused(window);
            let (label, label_color) = match (&row.trigger, capturing) {
                (_, true) => (
                    rust_i18n::t!("global_shortcuts.press_keys").into_owned(),
                    t.accent_text,
                ),
                (Some(trigger), false) => (trigger.label(), t.fg),
                (None, false) => (
                    rust_i18n::t!("global_shortcuts.not_set").into_owned(),
                    t.muted,
                ),
            };
            let note = if let Some(other) = self.clash(i) {
                Some((
                    rust_i18n::t!("global_shortcuts.clash", other = other).into_owned(),
                    t.warning,
                ))
            } else if row.needs_modifier {
                Some((
                    rust_i18n::t!("global_shortcuts.needs_modifier").into_owned(),
                    t.warning,
                ))
            } else {
                None
            };
            let field = div()
                .id(("shortcut-capture", i))
                .key_context(CAPTURE)
                .track_focus(&row.capture)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .w(widgets::sized(190.0))
                .h(widgets::sized(widgets::HEIGHT))
                .px_2()
                .rounded_md()
                .border_1()
                .border_color(if capturing {
                    t.border_focused
                } else {
                    t.border_variant
                })
                .bg(t.surface)
                .text_color(label_color)
                .cursor_pointer()
                .child(label)
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                    this.capture(i, event, window, cx)
                }))
                .on_action(cx.listener(|this, _: &StopCapture, window, cx| {
                    window.focus(&this.focus, cx);
                    cx.notify();
                }))
                .on_action(cx.listener(move |this, _: &ClearTrigger, window, cx| {
                    this.rows[i].trigger = None;
                    this.rows[i].needs_modifier = false;
                    window.focus(&this.focus, cx);
                    cx.notify();
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.rows[i].capture, cx);
                    cx.notify();
                }));
            let clear = div()
                .id(("shortcut-clear", i))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(widgets::sized(widgets::HEIGHT))
                .rounded_md()
                .when(row.trigger.is_some(), |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(t.hover))
                        .child(widgets::icon("close", 12.0, t.muted))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.rows[i].trigger = None;
                            this.rows[i].needs_modifier = false;
                            cx.notify();
                        }))
                });
            div()
                .flex()
                .mirrored()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .child(row.description.clone()),
                        )
                        .child(match note {
                            Some((text, color)) => div()
                                .map(widgets::small)
                                .text_color(color)
                                .truncate()
                                .child(text),
                            None => div()
                                .map(widgets::small)
                                .text_color(t.muted)
                                .truncate()
                                .child(row.id.clone()),
                        }),
                )
                .child(field)
                .child(clear)
        });

        let list = widgets::list_box(&t)
            .flex()
            .flex_col()
            .flex_initial()
            .min_h_0()
            .child(
                div()
                    .id("shortcut-rows")
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows),
            );

        let hint = self.hint.clone().map(|Hint { message, line }| {
            let copy = line.map(|line| {
                let copy_line = line.clone();
                div()
                    .flex()
                    .mirrored()
                    .items_center()
                    .gap_2()
                    .child(
                        widgets::field_frame(false, &t)
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(line)),
                    )
                    .child(
                        widgets::button(
                            "copy-include",
                            if self.copied {
                                rust_i18n::t!("global_shortcuts.copied").into_owned()
                            } else {
                                rust_i18n::t!("global_shortcuts.copy").into_owned()
                            },
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            crate::memory::copy(ClipboardItem::new_string(copy_line.clone()), cx);
                            this.copied = true;
                            cx.notify();
                        })),
                    )
            });
            widgets::callout(&t)
                .child(
                    div()
                        .flex()
                        .mirrored()
                        .items_start()
                        .gap_2()
                        .child(widgets::icon("warning", 14.0, t.warning))
                        // Without a width bound the note runs past the dialog instead of wrapping.
                        .child(div().flex_1().min_w_0().text_sm().child(message)),
                )
                .children(copy)
        });

        let icon = self
            .app
            .as_ref()
            .map(|a| widgets::app_icon(a.icon.clone(), &a.name, 40.0, &t));
        let can_confirm = !self.clashes();
        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.confirm(window)))
            .child(dialog::header(
                icon,
                self.title(),
                Some(
                    rust_i18n::t!("global_shortcuts.subtitle")
                        .into_owned()
                        .into(),
                ),
                &t,
            ))
            .child(
                dialog::body()
                    .child(list)
                    .child(widgets::note(
                        rust_i18n::t!("global_shortcuts.hint").into_owned(),
                        &t,
                    ))
                    .children(hint),
            )
            .child(
                dialog::footer(&t)
                    .child(
                        widgets::button(
                            "cancel",
                            rust_i18n::t!("global_shortcuts.cancel").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "confirm",
                            if self.configure {
                                rust_i18n::t!("global_shortcuts.save").into_owned()
                            } else {
                                rust_i18n::t!("global_shortcuts.bind").into_owned()
                            },
                            Kind::Primary,
                            !can_confirm,
                            &t,
                        )
                        .when(can_confirm, |b| {
                            b.on_click(cx.listener(|this, _, window, _| this.confirm(window)))
                        }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger(text: &str) -> Trigger {
        Trigger::parse(text).unwrap()
    }

    fn property(listed: &Listed, key: &str) -> Option<String> {
        string(&listed.1, key)
    }

    fn request(id: &str, preferred: Option<&str>) -> Requested {
        Requested {
            id: id.into(),
            description: id.into(),
            preferred: preferred.map(trigger),
        }
    }

    /// ashpd reads `trigger_description` as a required string, so one entry without it would
    /// cost the application every shortcut.
    #[test]
    fn results_leave_out_the_shortcuts_that_are_not_bound() {
        let mut bound = Shortcut::new("toggle", "Toggle the player", Some(trigger("CTRL+SHIFT+p")));
        bound.bound = true;
        let mut refused = Shortcut::new("focus", "Focus", Some(trigger("LOGO+space")));
        refused.refused = true;
        let unassigned = Shortcut::new("mute", "Mute", None);

        let results = listing(&[refused.clone(), bound, unassigned.clone()]);
        let listed = Vec::<Listed>::try_from(results["shortcuts"].try_clone().unwrap()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "toggle");
        assert_eq!(
            property(&listed[0], "description").as_deref(),
            Some("Toggle the player")
        );
        assert_eq!(
            property(&listed[0], "trigger_description").as_deref(),
            Some("Ctrl+Shift+P")
        );

        // Nothing bound is an empty list, not a missing one.
        let none = listing(&[refused, unassigned]);
        let none = Vec::<Listed>::try_from(none["shortcuts"].try_clone().unwrap()).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn an_empty_description_falls_back_to_the_id() {
        assert_eq!(Shortcut::new("mute", "", None).description, "mute");
    }

    #[test]
    fn requests_are_read_with_their_preferred_trigger() {
        let mut properties = Dict::new();
        properties.insert(
            "description".into(),
            Variant::from("Mute".to_owned()).try_into().unwrap(),
        );
        properties.insert(
            "preferred_trigger".into(),
            Variant::from("LOGO+m".to_owned()).try_into().unwrap(),
        );
        let mut bad = Dict::new();
        bad.insert(
            "preferred_trigger".into(),
            Variant::from("HYPER+?".to_owned()).try_into().unwrap(),
        );
        let mut typing = Dict::new();
        typing.insert(
            "preferred_trigger".into(),
            Variant::from("space".to_owned()).try_into().unwrap(),
        );
        let read = requested(vec![
            ("mute".into(), properties),
            ("odd".into(), bad),
            ("talk".into(), typing),
        ]);
        assert_eq!(read[0].description, "Mute");
        assert_eq!(read[0].preferred, Some(trigger("LOGO+m")));
        assert_eq!(read[1].preferred, None);
        // A key that typing needs is not offered for grabbing.
        assert_eq!(read[2].preferred, None);
    }

    #[test]
    fn known_ids_are_not_asked_about_again() {
        let mut saved = std::collections::BTreeMap::new();
        saved.insert(
            "kept".to_owned(),
            Saved::new("Kept", Some(&trigger("ALT+k"))),
        );
        saved.insert("cleared".to_owned(), Saved::new("Cleared", None));
        saved.insert(
            "garbled".to_owned(),
            Saved {
                description: "Garbled".into(),
                trigger: Some("HYPER+g".into()),
            },
        );
        let wanted = [
            request("kept", Some("CTRL+k")),
            request("cleared", Some("CTRL+c")),
            request("garbled", None),
            request("fresh", Some("CTRL+f")),
        ];
        let (known, unknown) = resolve(&wanted, &saved);
        // The saved key beats the application's preference, and clearing it sticks.
        assert_eq!(known["kept"], Some(trigger("ALT+k")));
        assert_eq!(known["cleared"], None);
        let unknown: Vec<&str> = unknown.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(unknown, ["garbled", "fresh"]);
    }

    /// A dialog with two shortcuts, the first without a key, and the answer channel.
    fn open(
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<Binder>,
        futures::channel::oneshot::Receiver<Vec<Option<Trigger>>>,
        gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            dialog::bind_keys(cx);
            bind_keys(cx);
        });
        let (reply, answer) = Reply::detached();
        let rows = vec![
            Row {
                id: "toggle".into(),
                description: "Toggle".into(),
                trigger: None,
            },
            Row {
                id: "mute".into(),
                description: "Mute".into(),
                trigger: Some(trigger("CTRL+m")),
            },
        ];
        let (view, cx) = cx
            .add_window_view(|window, cx| Binder::new(None, rows, None, false, reply, window, cx));
        (view, answer, cx)
    }

    fn start_capture(view: &gpui::Entity<Binder>, row: usize, cx: &mut gpui::VisualTestContext) {
        view.update_in(cx, |b, window, cx| window.focus(&b.rows[row].capture, cx));
    }

    fn keys(view: &gpui::Entity<Binder>, cx: &gpui::VisualTestContext) -> Vec<Option<String>> {
        view.read_with(cx, |b, _| {
            b.rows
                .iter()
                .map(|r| r.trigger.as_ref().map(Trigger::xdg))
                .collect()
        })
    }

    #[gpui::test]
    fn the_next_key_combination_becomes_the_trigger(cx: &mut gpui::TestAppContext) {
        let (view, mut answer, mut cx) = open(cx);
        let cx = &mut cx;
        start_capture(&view, 0, cx);
        cx.simulate_keystrokes("ctrl-shift-a");
        assert_eq!(
            keys(&view, cx),
            [Some("CTRL+SHIFT+a".into()), Some("CTRL+m".into())]
        );
        // The capture is over: the key goes back to the dialog, which is still open.
        assert!(!view.update_in(cx, |b, window, _| b.rows[0].capture.is_focused(window)));
        assert!(matches!(answer.try_recv(), Ok(None)));

        start_capture(&view, 0, cx);
        cx.simulate_keystrokes("super-enter");
        assert_eq!(keys(&view, cx)[0].as_deref(), Some("LOGO+Return"));
    }

    #[gpui::test]
    fn escape_and_backspace_act_on_the_field_not_the_dialog(cx: &mut gpui::TestAppContext) {
        let (view, mut answer, mut cx) = open(cx);
        let cx = &mut cx;
        start_capture(&view, 1, cx);
        cx.simulate_keystrokes("escape");
        assert_eq!(keys(&view, cx)[1].as_deref(), Some("CTRL+m"));
        assert!(
            matches!(answer.try_recv(), Ok(None)),
            "escape must not cancel the dialog"
        );

        start_capture(&view, 1, cx);
        cx.simulate_keystrokes("backspace");
        assert_eq!(keys(&view, cx)[1], None);
        assert!(matches!(answer.try_recv(), Ok(None)));

        // Outside a field escape still cancels.
        cx.simulate_keystrokes("escape");
        assert!(answer.try_recv().is_err());
    }

    #[gpui::test]
    fn a_plain_letter_is_not_taken(cx: &mut gpui::TestAppContext) {
        let (view, _answer, mut cx) = open(cx);
        let cx = &mut cx;
        start_capture(&view, 0, cx);
        cx.simulate_keystrokes("a");
        assert_eq!(keys(&view, cx)[0], None);
        assert!(view.read_with(cx, |b, _| b.rows[0].needs_modifier));
        cx.simulate_keystrokes("alt-a");
        assert_eq!(keys(&view, cx)[0].as_deref(), Some("ALT+a"));
        assert!(view.read_with(cx, |b, _| !b.rows[0].needs_modifier));
    }

    #[gpui::test]
    fn two_shortcuts_cannot_share_a_key(cx: &mut gpui::TestAppContext) {
        let (view, mut answer, mut cx) = open(cx);
        let cx = &mut cx;
        start_capture(&view, 0, cx);
        cx.simulate_keystrokes("ctrl-m");
        assert_eq!(
            view.read_with(cx, |b, _| b.clash(0).map(str::to_owned))
                .as_deref(),
            Some("Mute")
        );
        // Enter would confirm, but not while two shortcuts share a key.
        cx.simulate_keystrokes("enter");
        assert!(matches!(answer.try_recv(), Ok(None)));

        start_capture(&view, 0, cx);
        cx.simulate_keystrokes("ctrl-t");
        cx.simulate_keystrokes("enter");
        let answers = answer.try_recv().expect("open").expect("answered");
        assert_eq!(
            answers
                .iter()
                .map(|t| t.as_ref().map(Trigger::xdg))
                .collect::<Vec<_>>(),
            [Some("CTRL+t".to_owned()), Some("CTRL+m".to_owned())]
        );
    }
}
