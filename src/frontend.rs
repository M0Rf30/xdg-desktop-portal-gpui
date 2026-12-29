//! What the frontend (`xdg-desktop-portal`) made here ends when the frontend leaves the bus:
//! one that crashed or was restarted can no longer close its sessions, which would stay armed
//! or keep injecting input. [`owns`] ties an exported object to its caller; one watch of the
//! bus, shared by every portal, calls `Close` on what a vanished caller had, so each object
//! ends the way it always does.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard},
};

use futures::{StreamExt, executor::block_on, lock::Mutex as AsyncMutex};
use zbus::{
    Connection, OwnedObjectPath,
    fdo::{DBusProxy, NameOwnerChangedStream},
    message::Header,
    names::{BusName, UniqueName},
};

/// The interface whose `Close` ends an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Session,
    Request,
}

impl Kind {
    fn interface(self) -> &'static str {
        match self {
            Kind::Session => "org.freedesktop.impl.portal.Session",
            Kind::Request => "org.freedesktop.impl.portal.Request",
        }
    }
}

/// Whose each object is.
#[derive(Default)]
struct Owners(HashMap<OwnedObjectPath, (String, Kind)>);

impl Owners {
    /// Takes what `owner` has, forgetting it.
    fn take(&mut self, owner: &str) -> Vec<(OwnedObjectPath, Kind)> {
        let taken: Vec<_> = self
            .0
            .iter()
            .filter(|(_, (of, _))| of == owner)
            .map(|(path, (_, kind))| (path.clone(), *kind))
            .collect();
        for (path, _) in &taken {
            self.0.remove(path);
        }
        taken
    }
}

static OWNERS: LazyLock<Mutex<Owners>> = LazyLock::new(Mutex::default);

/// Whether the bus is being watched.
static WATCHING: AsyncMutex<bool> = AsyncMutex::new(false);

fn owners() -> MutexGuard<'static, Owners> {
    OWNERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ties the object exported at `path` to the caller of `header`: when that leaves the bus,
/// `Close` of the object's `kind` is called on it. Call it once the object is exported.
pub async fn owns(
    connection: &Connection,
    header: &Header<'_>,
    path: &OwnedObjectPath,
    kind: Kind,
) {
    // Only a peer-to-peer connection has calls without a sender, and no names to watch.
    let Some(owner) = header.sender() else {
        return;
    };
    if let Err(e) = tie(connection, owner, path, kind).await {
        log::warn!("cannot watch {owner}, which {path} belongs to: {e}");
    }
}

/// Forgets an object that ended while its caller lives on.
pub fn forget(path: &OwnedObjectPath) {
    owners().0.remove(path);
}

async fn tie(
    connection: &Connection,
    owner: &UniqueName<'_>,
    path: &OwnedObjectPath,
    kind: Kind,
) -> zbus::Result<()> {
    let dbus = DBusProxy::new(connection).await?;
    {
        let mut watching = WATCHING.lock().await;
        if !*watching {
            let changes = dbus.receive_name_owner_changed().await?;
            let connection = connection.clone();
            std::thread::Builder::new()
                .name("frontend-watch".into())
                .spawn(move || block_on(watch(connection, changes)))?;
            *watching = true;
        }
    }
    owners()
        .0
        .insert(path.clone(), (owner.as_str().to_owned(), kind));
    // It may have left while what it asked for was being made, before the watch could tell.
    if !dbus.name_has_owner(BusName::from(owner.clone())).await? {
        close_all(connection, owner.as_str()).await;
    }
    Ok(())
}

async fn watch(connection: Connection, mut changes: NameOwnerChangedStream) {
    while let Some(change) = changes.next().await {
        let Ok(args) = change.args() else { continue };
        if args.new_owner().is_none()
            && let BusName::Unique(name) = args.name()
        {
            close_all(&connection, name.as_str()).await;
        }
    }
}

/// Closes what `owner` had, as it would have.
async fn close_all(connection: &Connection, owner: &str) {
    let gone = owners().take(owner);
    let ourselves = connection.unique_name().map(|name| name.as_str());
    for (path, kind) in gone {
        if let Err(e) = connection
            .call_method(ourselves, &path, Some(kind.interface()), "Close", &())
            .await
        {
            // Most often it was closed long ago.
            log::debug!("cannot close {path} of {owner}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vanished_owner_is_left_with_only_its_own_and_only_once() {
        let path = |p: &str| OwnedObjectPath::try_from(p).expect("a path");
        let mut owners = Owners::default();
        for (at, owner) in [("/a", ":1.1"), ("/b", ":1.2"), ("/c", ":1.1")] {
            owners.0.insert(path(at), (owner.into(), Kind::Session));
        }
        // A path made again belongs to whoever made it last.
        owners.0.insert(path("/c"), (":1.2".into(), Kind::Request));

        assert_eq!(owners.take(":1.1"), [(path("/a"), Kind::Session)]);
        assert!(owners.take(":1.1").is_empty());
        assert_eq!(owners.take(":1.2").len(), 2);
    }
}
