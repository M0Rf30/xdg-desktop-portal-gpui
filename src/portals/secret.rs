//! `org.freedesktop.impl.portal.Secret`: gives a sandboxed app a master secret of its own, to
//! encrypt whatever it keeps on disk.
//!
//! Like gnome-keyring's built-in portal, the secret is 64 random bytes kept in the user's
//! Secret Service (`org.freedesktop.secrets`: gnome-keyring, KWallet, KeePassXC, oo7), in the
//! default collection, as an item with the attributes `app_id` and `xdg:schema`, and the raw
//! bytes are what the app reads. The first request of an app creates it, later ones read it
//! back, so the app gets the same bytes for as long as the item lives.
//!
//! The app encrypts its data with that secret, so a different one after a switch of backend
//! would lose the data. Before creating anything, the portal therefore looks for the item the
//! other backends would have made for the app (see [`known_shapes`]: gnome-keyring, oo7 and KDE)
//! and uses the first it finds.
//!
//! The Secret Service is spoken to directly over the session bus, with the `plain` session
//! algorithm: the bus is local and private to the user, and the alternative (a Diffie-Hellman
//! exchange plus AES) would pull in a crypto stack for no gain in security. A locked collection
//! is unlocked through the service's own prompt, parented to the app's window; a service that is
//! not there, or that fails, answers the request with [`request::OTHER`]. A prompt the user
//! dismisses answers it with [`request::CANCELLED`].
//!
//! The `token` option of the request is an identifier a backend may hand back for the app to
//! present next time. This one never returns a token (the secret is found by the app ID alone),
//! so whatever token an app sends is ignored.

use std::{collections::HashMap, io::Write, os::fd::OwnedFd};

use futures::{
    StreamExt,
    executor::block_on,
    future::{self, Either},
    lock::Mutex,
};
use zbus::{
    Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Proxy, Variant,
    proxy::{self, CacheProperties},
};

use crate::{
    bridge::unblock,
    request::{self, Results},
};

/// The well-known name of the Secret Service.
const SERVICE: &str = "org.freedesktop.secrets";
/// Where the Secret Service has its `Service` object.
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SERVICE_INTERFACE: &str = "org.freedesktop.Secret.Service";
const COLLECTION_INTERFACE: &str = "org.freedesktop.Secret.Collection";
const ITEM_INTERFACE: &str = "org.freedesktop.Secret.Item";
const SESSION_INTERFACE: &str = "org.freedesktop.Secret.Session";
const PROMPT_INTERFACE: &str = "org.freedesktop.Secret.Prompt";

/// The alias of the collection that holds the secrets.
const DEFAULT_ALIAS: &str = "default";
/// What the service answers for "no object", in place of a path.
const NONE: &str = "/";
/// The `xdg:schema` of the items, the one gnome-keyring's portal sets.
const SCHEMA: &str = "org.freedesktop.portal.Secret";
/// The KWallet folder KDE's portal keeps its secrets in.
const KDE_FOLDER: &str = "xdg-desktop-portal";
/// Bytes of a new secret.
const SECRET_LEN: usize = 64;
/// Version 2 of the backend interface adds `parent_window` and `activation_token`.
const VERSION: u32 = 2;

/// A Secret Service `Secret` structure: session, parameters, value, content type.
type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

/// Why no secret could be fetched.
#[derive(Debug)]
enum Error {
    /// The user dismissed a prompt of the service.
    Dismissed,
    /// The service is missing, refused, or answered something unusable.
    Failed(String),
}

impl From<zbus::Error> for Error {
    fn from(e: zbus::Error) -> Self {
        Error::Failed(e.to_string())
    }
}

pub struct Portal {
    /// Held from the look-up to the creation of an item, so two requests of one app at once
    /// cannot each create a secret.
    busy: Mutex<()>,
}

impl Default for Portal {
    fn default() -> Self {
        Self {
            busy: Mutex::new(()),
        }
    }
}

/// A call to make on a Secret Service object once the work it cleans up after is over:
/// [`Cleanup::run`] makes it, and when the work is cancelled instead (the future dropped at an
/// await) the drop makes it in the background.
struct Cleanup {
    connection: Connection,
    path: OwnedObjectPath,
    interface: &'static str,
    method: &'static str,
    armed: bool,
}

impl Cleanup {
    fn new(
        connection: &Connection,
        path: &OwnedObjectPath,
        interface: &'static str,
        method: &'static str,
    ) -> Self {
        Self {
            connection: connection.clone(),
            path: path.clone(),
            interface,
            method,
            armed: true,
        }
    }

    /// Skips the call: the work it would clean up after is done.
    fn disarm(mut self) {
        self.armed = false;
    }

    /// Makes the call now and waits for it.
    async fn run(mut self) {
        self.armed = false;
        let (interface, method) = (self.interface, self.method);
        let call = self.connection.call_method(
            Some(SERVICE),
            self.path.clone(),
            Some(interface),
            method,
            &(),
        );
        if let Err(e) = call.await {
            log::debug!("Secret Service {interface}.{method} failed: {e}");
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (connection, path) = (self.connection.clone(), self.path.clone());
        let (interface, method) = (self.interface, self.method);
        std::thread::spawn(move || {
            let call = connection.call_method(Some(SERVICE), path, Some(interface), method, &());
            if let Err(e) = block_on(call) {
                log::debug!("Secret Service {interface}.{method} failed: {e}");
            }
        });
    }
}

async fn proxy(
    connection: &Connection,
    path: &OwnedObjectPath,
    interface: &'static str,
) -> zbus::Result<Proxy<'static>> {
    // Every proxy is used for a call or two and dropped: no property cache (and no task that
    // keeps it up to date) for the one `Locked` read.
    proxy::Builder::new(connection)
        .destination(SERVICE)
        .path(path.clone())
        .interface(interface)
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

fn is_none(path: &OwnedObjectPath) -> bool {
    path.as_str() == NONE
}

/// Runs the service's prompt object `prompt` over the window `window_id` and returns what the
/// user's answer produced. Dropping this closes the prompt.
async fn prompt(
    connection: &Connection,
    prompt: &OwnedObjectPath,
    window_id: &str,
) -> Result<OwnedVariant, Error> {
    let proxy = proxy(connection, prompt, PROMPT_INTERFACE).await?;
    // Subscribed before `Prompt` starts it, so a quick answer is not missed.
    let mut completed = proxy.receive_signal("Completed").await?;
    // A service that exits or restarts takes the prompt with it: `Completed` never comes.
    let mut owner_changed = proxy.receive_owner_changed().await?;
    let dismiss = Cleanup::new(connection, prompt, PROMPT_INTERFACE, "Dismiss");
    proxy.call::<_, _, ()>("Prompt", &(window_id,)).await?;
    let signal = match future::select(completed.next(), owner_changed.next()).await {
        Either::Left((signal, _)) => {
            signal.ok_or_else(|| Error::Failed("the connection ended during a prompt".into()))?
        }
        Either::Right(_) => {
            // Nothing left to dismiss, and a call would only start the service again.
            dismiss.disarm();
            return Err(Error::Failed(
                "the Secret Service went away during a prompt".into(),
            ));
        }
    };
    dismiss.disarm();
    let (dismissed, result): (bool, OwnedVariant) = signal.body().deserialize()?;
    if dismissed {
        Err(Error::Dismissed)
    } else {
        Ok(result)
    }
}

/// The collection the secrets live in, made (through the service's prompt, if it has one)
/// when the user has no default one yet.
async fn default_collection(
    connection: &Connection,
    service: &Proxy<'_>,
    window_id: &str,
) -> Result<OwnedObjectPath, Error> {
    let found: OwnedObjectPath = service.call("ReadAlias", &(DEFAULT_ALIAS,)).await?;
    if !is_none(&found) {
        return Ok(found);
    }
    log::info!("the Secret Service has no default collection, creating one");
    let properties = HashMap::from([(
        "org.freedesktop.Secret.Collection.Label",
        Variant::from("Default keyring"),
    )]);
    let (created, pending): (OwnedObjectPath, OwnedObjectPath) = service
        .call("CreateCollection", &(properties, DEFAULT_ALIAS))
        .await?;
    if is_none(&pending) {
        return Ok(created);
    }
    let result = prompt(connection, &pending, window_id).await?;
    let created = OwnedObjectPath::try_from(result)
        .map_err(|e| Error::Failed(format!("the new collection is not a path: {e}")))?;
    Ok(created)
}

async fn is_locked(connection: &Connection, collection: &OwnedObjectPath) -> zbus::Result<bool> {
    proxy(connection, collection, COLLECTION_INTERFACE)
        .await?
        .get_property("Locked")
        .await
}

/// Makes `collection` usable, asking the user to unlock it when it is locked.
async fn unlock(
    connection: &Connection,
    service: &Proxy<'_>,
    collection: &OwnedObjectPath,
    window_id: &str,
) -> Result<(), Error> {
    if !is_locked(connection, collection).await? {
        return Ok(());
    }
    let (_, pending): (Vec<OwnedObjectPath>, OwnedObjectPath) = service
        .call("Unlock", &(vec![ObjectPath::from(collection)],))
        .await?;
    if !is_none(&pending) {
        prompt(connection, &pending, window_id).await?;
    }
    if is_locked(connection, collection).await? {
        return Err(Error::Failed("the collection is still locked".into()));
    }
    Ok(())
}

/// Bytes from the system's random source.
fn random_secret() -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut secret = vec![0; SECRET_LEN];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut secret)?;
    Ok(secret)
}

/// The attribute sets under which the portal backends keep the secret of `app_id`, in the order
/// they are tried. Apps encrypt their data with the secret, so one that another backend made
/// must be found and used, never replaced by a new one:
///
/// 1. what this backend and gnome-keyring's built-in portal create (`app_id` and `xdg:schema`),
/// 2. what gnome-keyring looks up by and oo7's portal creates (`app_id` alone), which also
///    matches the first,
/// 3. what KDE's `ksecretd` shows of the entry its own portal keeps under the KWallet folder
///    `xdg-desktop-portal` with the key `app_id`: `server` is the folder and `user` the key.
fn known_shapes(app_id: &str) -> [HashMap<&str, &str>; 3] {
    [
        HashMap::from([("app_id", app_id), ("xdg:schema", SCHEMA)]),
        HashMap::from([("app_id", app_id)]),
        HashMap::from([("server", KDE_FOLDER), ("user", app_id)]),
    ]
}

/// The secret of `app_id` in `collection`: the one any backend stored, else a new one, stored
/// the way gnome-keyring's portal stores its own so that it finds it again.
async fn find_or_create(
    connection: &Connection,
    collection: &OwnedObjectPath,
    session: &OwnedObjectPath,
    app_id: &str,
    window_id: &str,
) -> Result<Vec<u8>, Error> {
    let collection_proxy = proxy(connection, collection, COLLECTION_INTERFACE).await?;
    for shape in known_shapes(app_id) {
        let items: Vec<OwnedObjectPath> = collection_proxy.call("SearchItems", &(&shape,)).await?;
        if let Some(item) = items.first() {
            let (_, _, value, _): Secret = proxy(connection, item, ITEM_INTERFACE)
                .await?
                .call("GetSecret", &(session,))
                .await?;
            return Ok(value);
        }
    }
    let [attributes, ..] = known_shapes(app_id);

    log::debug!("no secret for {app_id:?} yet, creating one");
    let value = unblock(random_secret)
        .await
        .map_err(|e| Error::Failed(format!("no random bytes: {e}")))?;
    let properties = HashMap::from([
        (
            "org.freedesktop.Secret.Item.Label",
            Variant::from(format!("Application key for {app_id}")),
        ),
        (
            "org.freedesktop.Secret.Item.Attributes",
            Variant::from(attributes),
        ),
    ]);
    let secret: Secret = (
        session.clone(),
        Vec::new(),
        value.clone(),
        "application/octet-stream".into(),
    );
    let (_, pending): (OwnedObjectPath, OwnedObjectPath) = collection_proxy
        .call("CreateItem", &(properties, secret, false))
        .await?;
    if !is_none(&pending) {
        prompt(connection, &pending, window_id).await?;
    }
    Ok(value)
}

/// The secret of `app_id`, from the Secret Service reached through `connection`.
async fn retrieve(
    connection: &Connection,
    app_id: &str,
    window_id: &str,
) -> Result<Vec<u8>, Error> {
    let service_path = OwnedObjectPath::try_from(SERVICE_PATH).expect("a valid path");
    let service = proxy(connection, &service_path, SERVICE_INTERFACE).await?;
    let (_, session): (OwnedVariant, OwnedObjectPath) = service
        .call("OpenSession", &("plain", Variant::from("")))
        .await?;
    // Closed after the work, whatever it came to, and by the drop if it is cancelled.
    let close = Cleanup::new(connection, &session, SESSION_INTERFACE, "Close");

    let secret = async {
        let collection = default_collection(connection, &service, window_id).await?;
        unlock(connection, &service, &collection, window_id).await?;
        find_or_create(connection, &collection, &session, app_id, window_id).await
    }
    .await;
    close.run().await;
    secret
}

/// Writes `secret` to `fd`, which the app gave as a pipe or a socket, and closes it.
fn deliver(fd: OwnedFd, secret: &[u8]) -> std::io::Result<()> {
    std::fs::File::from(fd).write_all(secret)
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Secret")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }

    #[zbus(out_args("response", "results"))]
    async fn retrieve_secret(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        fd: zbus::OwnedFd,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let window_id = options
            .get("parent_window")
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .unwrap_or_default();
        let fd = OwnedFd::from(fd);
        let work = async {
            let secret = {
                let _one_at_a_time = self.busy.lock().await;
                retrieve(connection, &app_id, &window_id).await
            };
            let secret = match secret {
                Ok(secret) => secret,
                Err(Error::Dismissed) => return request::cancelled(),
                Err(Error::Failed(e)) => {
                    log::warn!("no secret for {app_id:?}: {e}");
                    return request::failed();
                }
            };
            match unblock(move || deliver(fd, &secret)).await {
                Ok(()) => (request::SUCCESS, Results::new()),
                Err(e) => {
                    log::warn!("cannot write the secret of {app_id:?} to the app: {e}");
                    request::failed()
                }
            }
        };
        request::run(connection, handle, work).await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Read,
        sync::{Arc, Mutex as StdMutex, MutexGuard},
        time::Duration,
    };

    use futures::executor::block_on;
    use zbus::{fdo, object_server::SignalEmitter};

    use super::*;

    /// What the fake Secret Service keeps and was asked.
    #[derive(Default)]
    struct State {
        /// Whether there is a default collection to read the alias of.
        has_default: bool,
        locked: bool,
        /// The user dismisses the prompts instead of answering them.
        dismiss: bool,
        /// The service drops off the bus instead of completing a prompt.
        vanish: bool,
        /// The service refuses to open sessions.
        refuse_sessions: bool,
        /// The algorithms of the `OpenSession` calls.
        algorithms: Vec<String>,
        /// The attributes and the secret of every item.
        items: Vec<(HashMap<String, String>, Vec<u8>)>,
        /// The labels of the items created through `CreateItem`.
        labels: Vec<String>,
        /// The window IDs the prompts were started with.
        windows: Vec<String>,
        created_collection: bool,
        sessions_closed: usize,
        prompts_dismissed: usize,
    }

    type Shared = Arc<StdMutex<State>>;

    fn lock(state: &Shared) -> MutexGuard<'_, State> {
        state.lock().unwrap_or_else(|e| e.into_inner())
    }

    const COLLECTION: &str = "/org/freedesktop/secrets/collection/login";
    const SESSION: &str = "/org/freedesktop/secrets/session/s1";
    const PROMPT: &str = "/org/freedesktop/secrets/prompt/p1";
    /// Items are exported up front, the fake only decides which of them exist.
    const ITEMS: usize = 8;

    fn path(s: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(s).expect("a valid path")
    }

    fn item_path(index: usize) -> String {
        format!("{COLLECTION}/{index}")
    }

    struct FakeService(Shared);

    #[zbus::interface(name = "org.freedesktop.Secret.Service")]
    impl FakeService {
        fn open_session(
            &self,
            algorithm: String,
            _input: OwnedVariant,
        ) -> fdo::Result<(OwnedVariant, OwnedObjectPath)> {
            let mut state = lock(&self.0);
            state.algorithms.push(algorithm.clone());
            if state.refuse_sessions || algorithm != "plain" {
                return Err(fdo::Error::NotSupported(algorithm));
            }
            let output = OwnedVariant::try_from(Variant::from("")).expect("a string");
            Ok((output, path(SESSION)))
        }

        fn read_alias(&self, name: String) -> OwnedObjectPath {
            let has_default = lock(&self.0).has_default;
            if name == "default" && has_default {
                path(COLLECTION)
            } else {
                path("/")
            }
        }

        fn create_collection(
            &self,
            _properties: HashMap<String, OwnedVariant>,
            alias: String,
        ) -> (OwnedObjectPath, OwnedObjectPath) {
            let mut state = lock(&self.0);
            assert_eq!(alias, "default");
            state.created_collection = true;
            state.has_default = true;
            (path(COLLECTION), path("/"))
        }

        fn unlock(&self, objects: Vec<OwnedObjectPath>) -> (Vec<OwnedObjectPath>, OwnedObjectPath) {
            assert_eq!(objects, vec![path(COLLECTION)]);
            (Vec::new(), path(PROMPT))
        }
    }

    struct FakeCollection(Shared);

    #[zbus::interface(name = "org.freedesktop.Secret.Collection")]
    impl FakeCollection {
        #[zbus(property)]
        fn locked(&self) -> bool {
            lock(&self.0).locked
        }

        fn search_items(&self, attributes: HashMap<String, String>) -> Vec<OwnedObjectPath> {
            let state = lock(&self.0);
            state
                .items
                .iter()
                .enumerate()
                .filter(|(_, (have, _))| attributes.iter().all(|(k, v)| have.get(k) == Some(v)))
                .map(|(i, _)| path(&item_path(i)))
                .collect()
        }

        fn create_item(
            &self,
            properties: HashMap<String, OwnedVariant>,
            secret: Secret,
            replace: bool,
        ) -> fdo::Result<(OwnedObjectPath, OwnedObjectPath)> {
            assert!(!replace);
            let (session, parameters, value, content_type) = secret;
            assert_eq!(session, path(SESSION));
            assert!(parameters.is_empty());
            assert_eq!(content_type, "application/octet-stream");
            let attributes = properties
                .get("org.freedesktop.Secret.Item.Attributes")
                .expect("attributes");
            let attributes: HashMap<String, String> =
                attributes.try_clone().unwrap().try_into().unwrap();
            let label: String = properties
                .get("org.freedesktop.Secret.Item.Label")
                .expect("a label")
                .try_clone()
                .unwrap()
                .try_into()
                .unwrap();
            let mut state = lock(&self.0);
            assert!(state.items.len() < ITEMS);
            state.labels.push(label);
            state.items.push((attributes, value));
            let index = state.items.len() - 1;
            Ok((path(&item_path(index)), path("/")))
        }
    }

    struct FakeItem(Shared, usize);

    #[zbus::interface(name = "org.freedesktop.Secret.Item")]
    impl FakeItem {
        fn get_secret(&self, session: OwnedObjectPath) -> Secret {
            assert_eq!(session, path(SESSION));
            let value = lock(&self.0).items[self.1].1.clone();
            (
                session,
                Vec::new(),
                value,
                "application/octet-stream".into(),
            )
        }
    }

    struct FakeSession(Shared);

    #[zbus::interface(name = "org.freedesktop.Secret.Session")]
    impl FakeSession {
        fn close(&self) {
            lock(&self.0).sessions_closed += 1;
        }
    }

    struct FakePrompt(Shared);

    #[zbus::interface(name = "org.freedesktop.Secret.Prompt")]
    impl FakePrompt {
        async fn prompt(
            &self,
            window_id: String,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> fdo::Result<()> {
            let vanish = lock(&self.0).vanish;
            if vanish {
                // What the bus daemon tells of a name whose owner left, sender included: zbus
                // ignores the signal from anyone else.
                let left = zbus::Message::signal(
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "NameOwnerChanged",
                )
                .sender("org.freedesktop.DBus")
                .build(&(SERVICE, ":1.7", ""))
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
                return emitter
                    .connection()
                    .send(&left)
                    .await
                    .map_err(|e| fdo::Error::Failed(e.to_string()));
            }
            let dismissed = {
                let mut state = lock(&self.0);
                state.windows.push(window_id);
                if !state.dismiss {
                    state.locked = false;
                }
                state.dismiss
            };
            Self::completed(&emitter, dismissed, Variant::from(""))
                .await
                .map_err(|e| fdo::Error::Failed(e.to_string()))
        }

        fn dismiss(&self) {
            lock(&self.0).prompts_dismissed += 1;
        }

        #[zbus(signal)]
        async fn completed(
            emitter: &SignalEmitter<'_>,
            dismissed: bool,
            result: Variant<'_>,
        ) -> zbus::Result<()>;
    }

    /// A p2p connection to a peer that serves what `serve` adds to its builder, over a socket
    /// pair. The objects are served from the start: ones exported afterwards would leave the
    /// peer's first calls unanswered until its object server listens.
    async fn connect_to(
        serve: impl FnOnce(zbus::connection::Builder<'static>) -> zbus::connection::Builder<'static>,
    ) -> Connection {
        let (near, far) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        let server = zbus::connection::Builder::unix_stream(near)
            .server(zbus::Guid::generate())
            .p2p();
        let (service, client) = futures::try_join!(
            serve(server).build(),
            zbus::connection::Builder::unix_stream(far).p2p().build(),
        )
        .expect("peers");
        // The service side answers for as long as its handle lives.
        std::mem::forget(service);
        client
    }

    /// A connection to a fake Secret Service in the state `state`.
    async fn connect(state: &Shared) -> Connection {
        connect_to(|server| {
            let mut server = server
                .serve_at(SERVICE_PATH, FakeService(state.clone()))
                .serve_at(COLLECTION, FakeCollection(state.clone()))
                .serve_at(SESSION, FakeSession(state.clone()))
                .serve_at(PROMPT, FakePrompt(state.clone()));
            for index in 0..ITEMS {
                server = server.serve_at(item_path(index), FakeItem(state.clone(), index));
            }
            server
        })
        .await
    }

    fn state(locked: bool) -> Shared {
        Arc::new(StdMutex::new(State {
            has_default: true,
            locked,
            ..State::default()
        }))
    }

    /// Waits for the background cleanups (a session being closed) the fake counts.
    fn settle(state: &Shared, done: impl Fn(&State) -> bool) {
        for _ in 0..200 {
            if done(&lock(state)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the cleanup never reached the service");
    }

    #[test]
    fn the_first_request_creates_the_secret_and_later_ones_read_it_back() {
        let state = state(false);
        block_on(async {
            let client = connect(&state).await;
            let first = retrieve(&client, "org.example.App", "").await.unwrap();
            assert_eq!(first.len(), SECRET_LEN);
            let again = retrieve(&client, "org.example.App", "").await.unwrap();
            assert_eq!(again, first);
        });
        let state = lock(&state);
        assert_eq!(state.items.len(), 1);
        let (attributes, value) = &state.items[0];
        assert_eq!(
            attributes.get("app_id").map(String::as_str),
            Some("org.example.App")
        );
        assert_eq!(
            attributes.get("xdg:schema").map(String::as_str),
            Some(SCHEMA)
        );
        assert_eq!(value.len(), SECRET_LEN);
        assert_eq!(state.algorithms, ["plain", "plain"]);
        assert!(!state.created_collection);
    }

    #[test]
    fn each_app_has_a_secret_of_its_own() {
        let state = state(false);
        block_on(async {
            let client = connect(&state).await;
            let a = retrieve(&client, "org.example.A", "").await.unwrap();
            let b = retrieve(&client, "org.example.B", "").await.unwrap();
            assert_ne!(a, b);
            assert_eq!(retrieve(&client, "org.example.A", "").await.unwrap(), a);
        });
        assert_eq!(lock(&state).items.len(), 2);
    }

    /// An item as another backend stores it: its attributes and a 64-byte secret.
    fn foreign(attributes: &[(&str, &str)], fill: u8) -> (HashMap<String, String>, Vec<u8>) {
        (
            attributes
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            vec![fill; SECRET_LEN],
        )
    }

    /// The secret the portal hands out for `app` when the service already holds `items`, and
    /// how many items the service ends up with.
    fn retrieve_among(
        items: Vec<(HashMap<String, String>, Vec<u8>)>,
        app: &str,
    ) -> (Vec<u8>, usize) {
        let state = state(false);
        lock(&state).items = items;
        let secret = block_on(async {
            let client = connect(&state).await;
            retrieve(&client, app, "").await.unwrap()
        });
        let count = lock(&state).items.len();
        (secret, count)
    }

    const APP: &str = "org.example.App";

    #[test]
    fn the_item_gnome_keyrings_portal_made_is_used() {
        let item = foreign(&[("app_id", APP), ("xdg:schema", SCHEMA)], 1);
        assert_eq!(retrieve_among(vec![item], APP), (vec![1; SECRET_LEN], 1));
    }

    #[test]
    fn the_item_oo7s_portal_made_is_used() {
        // oo7 stores the app ID alone, with no schema.
        let item = foreign(&[("app_id", APP)], 2);
        assert_eq!(retrieve_among(vec![item], APP), (vec![2; SECRET_LEN], 1));
    }

    #[test]
    fn the_entry_kdes_portal_made_is_used() {
        // ksecretd exposes the KWallet entry `xdg-desktop-portal`/`<app id>` like this.
        let item = foreign(
            &[
                ("server", "xdg-desktop-portal"),
                ("user", APP),
                ("type", "binary"),
            ],
            3,
        );
        assert_eq!(retrieve_among(vec![item], APP), (vec![3; SECRET_LEN], 1));
    }

    #[test]
    fn our_own_shape_wins_over_the_others() {
        let items = vec![
            foreign(&[("server", "xdg-desktop-portal"), ("user", APP)], 3),
            foreign(&[("app_id", APP)], 2),
            foreign(&[("app_id", APP), ("xdg:schema", SCHEMA)], 1),
        ];
        assert_eq!(retrieve_among(items, APP), (vec![1; SECRET_LEN], 3));
    }

    #[test]
    fn the_app_id_alone_wins_over_kdes_entry() {
        let items = vec![
            foreign(&[("server", "xdg-desktop-portal"), ("user", APP)], 3),
            foreign(&[("app_id", APP)], 2),
        ];
        assert_eq!(retrieve_among(items, APP), (vec![2; SECRET_LEN], 2));
    }

    #[test]
    fn items_of_other_apps_and_other_programs_are_not_taken() {
        let items = vec![
            foreign(&[("app_id", "org.example.Other")], 1),
            foreign(
                &[
                    ("server", "xdg-desktop-portal"),
                    ("user", "org.example.Other"),
                ],
                2,
            ),
            foreign(&[("server", "imap.example.org"), ("user", APP)], 3),
            foreign(&[("xdg:schema", SCHEMA)], 4),
        ];
        let (secret, count) = retrieve_among(items, APP);
        assert_eq!(count, 5, "a new item is made");
        assert_eq!(secret.len(), SECRET_LEN);
        assert!(
            ![1u8, 2, 3, 4]
                .iter()
                .any(|&b| secret == vec![b; SECRET_LEN])
        );
    }

    #[test]
    fn a_new_item_has_the_attributes_and_label_gnome_keyrings_portal_gives_its_own() {
        let state = state(false);
        let secret = block_on(async {
            let client = connect(&state).await;
            retrieve(&client, APP, "").await.unwrap()
        });
        let state = lock(&state);
        let (attributes, value) = &state.items[0];
        let expected: HashMap<String, String> = [
            ("app_id".to_string(), APP.to_string()),
            (
                "xdg:schema".to_string(),
                "org.freedesktop.portal.Secret".to_string(),
            ),
        ]
        .into();
        assert_eq!(attributes, &expected);
        assert_eq!(value, &secret);
        assert_eq!(state.labels, [format!("Application key for {APP}")]);
    }

    #[test]
    fn the_session_is_closed_afterwards() {
        let state = state(false);
        block_on(async {
            let client = connect(&state).await;
            retrieve(&client, "org.example.App", "").await.unwrap();
        });
        settle(&state, |s| s.sessions_closed == 1);
    }

    #[test]
    fn a_locked_collection_is_unlocked_through_the_prompt_over_the_apps_window() {
        let state = state(true);
        let secret = block_on(async {
            let client = connect(&state).await;
            retrieve(&client, "org.example.App", "wayland:abc")
                .await
                .unwrap()
        });
        let state = lock(&state);
        assert_eq!(state.windows, ["wayland:abc"]);
        assert_eq!(state.items[0].1, secret);
    }

    #[test]
    fn a_dismissed_unlock_prompt_is_a_cancellation_that_stores_nothing() {
        let state = state(true);
        lock(&state).dismiss = true;
        let result = block_on(async {
            let client = connect(&state).await;
            retrieve(&client, "org.example.App", "").await
        });
        assert!(matches!(result, Err(Error::Dismissed)), "{result:?}");
        assert!(lock(&state).items.is_empty());
    }

    #[test]
    fn a_service_that_goes_away_during_a_prompt_is_a_failure() {
        let state = state(true);
        lock(&state).vanish = true;
        let result = block_on(async {
            let client = connect(&state).await;
            retrieve(&client, "org.example.App", "").await
        });
        assert!(matches!(result, Err(Error::Failed(_))), "{result:?}");
        assert!(lock(&state).items.is_empty());
    }

    #[test]
    fn a_missing_default_collection_is_created() {
        let state = Arc::new(StdMutex::new(State::default()));
        let secret = block_on(async {
            let client = connect(&state).await;
            retrieve(&client, "org.example.App", "").await.unwrap()
        });
        let state = lock(&state);
        assert!(state.created_collection);
        assert_eq!(state.items[0].1, secret);
    }

    #[test]
    fn a_service_that_is_not_there_is_a_failure() {
        // A peer with objects, but not the Secret Service's: it answers "unknown object".
        let result = block_on(async {
            let client =
                connect_to(|server| server.serve_at(SESSION, FakeSession(state(false)))).await;
            retrieve(&client, "org.example.App", "").await
        });
        assert!(matches!(result, Err(Error::Failed(_))), "{result:?}");
    }

    #[test]
    fn a_service_that_refuses_the_session_is_a_failure() {
        let state = state(false);
        lock(&state).refuse_sessions = true;
        let result = block_on(async {
            let client = connect(&state).await;
            retrieve(&client, "org.example.App", "").await
        });
        assert!(matches!(result, Err(Error::Failed(_))), "{result:?}");
        assert!(lock(&state).items.is_empty());
    }

    #[test]
    fn the_secret_reaches_the_apps_pipe_whole() {
        let (mut read, write) = std::io::pipe().expect("a pipe");
        let secret: Vec<u8> = (0..=255).collect();
        deliver(write.into(), &secret).expect("the pipe takes it");
        let mut received = Vec::new();
        read.read_to_end(&mut received).expect("the writer closed");
        assert_eq!(received, secret);
    }
}
