//! `org.freedesktop.impl.portal.Settings`: `org.freedesktop.appearance` plus whatever
//! namespaces the user's `config.toml` defines, served from [`crate::config`].

use zbus::{Connection, DBusError, Variant, object_server::SignalEmitter};

use crate::{
    OBJECT_PATH,
    bridge::Ui,
    config::{self, Namespaces},
};

/// What the frontend maps to its own error for an unknown setting.
#[derive(Debug, DBusError)]
#[zbus(prefix = "org.freedesktop.portal.Error")]
enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotFound(String),
}

pub struct Portal;

impl Portal {
    pub fn new(_ui: Ui) -> Self {
        config::follow(announce_changes);
        Self
    }
}

/// Whether `namespace` matches one `ReadAll` filter. An empty pattern matches everything, a
/// trailing `*` matches any namespace with that prefix (`org.example.*`), anything else must be
/// equal.
fn matches(pattern: &str, namespace: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => namespace.starts_with(prefix),
        None => pattern.is_empty() || pattern == namespace,
    }
}

/// Every `(namespace, key, value)` of `new` that is not in `old` or differs from it.
fn changed<'a>(
    old: &Namespaces,
    new: &'a Namespaces,
) -> Vec<(&'a str, &'a str, &'a Variant<'static>)> {
    new.iter()
        .flat_map(|(namespace, keys)| {
            keys.iter()
                .filter(move |(key, value)| {
                    old.get(namespace).and_then(|k| k.get(*key)) != Some(*value)
                })
                .map(move |(key, value)| (namespace.as_str(), key.as_str(), value))
        })
        .collect()
}

/// Emits `SettingChanged` for every value a reload changed.
async fn announce_changes(connection: Connection, mut changes: config::Changes) {
    let emitter = match SignalEmitter::new(&connection, OBJECT_PATH) {
        Ok(emitter) => emitter,
        Err(e) => return log::warn!("cannot emit SettingChanged: {e}"),
    };
    while let Some((old, new)) = changes.next().await {
        for (namespace, key, value) in changed(&old.settings, &new.settings) {
            log::debug!("setting changed: {namespace} {key}");
            if let Err(e) = Portal::setting_changed(&emitter, namespace, key, value).await {
                log::warn!("cannot emit SettingChanged for {namespace} {key}: {e}");
            }
        }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Settings")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    async fn read_all(
        &self,
        namespaces: Vec<String>,
        #[zbus(connection)] connection: &Connection,
    ) -> Namespaces {
        config::attach(connection);
        let snapshot = config::snapshot();
        snapshot
            .settings
            .iter()
            .filter(|(namespace, _)| {
                namespaces.is_empty() || namespaces.iter().any(|p| matches(p, namespace))
            })
            .map(|(namespace, keys)| (namespace.clone(), keys.clone()))
            .collect()
    }

    /// Deprecated in favour of `ReadAll`, still used by older frontends. The value goes out as
    /// the `v` the XML declares; the frontend wraps it once more for its own `Read`.
    async fn read(
        &self,
        namespace: &str,
        key: &str,
        #[zbus(connection)] connection: &Connection,
    ) -> Result<Variant<'static>, Error> {
        config::attach(connection);
        config::snapshot()
            .settings
            .get(namespace)
            .and_then(|keys| keys.get(key))
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("{namespace} {key} is not set")))
    }

    #[zbus(signal)]
    async fn setting_changed(
        emitter: &SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: &Variant<'_>,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn namespace_globs() {
        let ns = "org.freedesktop.appearance";
        assert!(matches("", ns));
        assert!(matches("*", ns));
        assert!(matches(ns, ns));
        assert!(matches("org.freedesktop.*", ns));
        assert!(matches("org.*", ns));
        assert!(!matches("org.gnome.*", ns));
        assert!(!matches("org.freedesktop", ns));
        assert!(!matches("org.freedesktop.appearance.extra", ns));
        assert!(!matches("org.freedesktop.appearance.*", ns));
    }

    #[test]
    fn only_changed_values_are_reported() {
        let ns = |pairs: &[(&str, u32)]| -> Namespaces {
            BTreeMap::from([(
                "a.b".to_owned(),
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), Variant::from(*v)))
                    .collect(),
            )])
        };
        let old = ns(&[("kept", 1), ("changed", 1)]);
        let new = ns(&[("kept", 1), ("changed", 2), ("added", 3)]);
        let keys: Vec<&str> = changed(&old, &new).into_iter().map(|(_, k, _)| k).collect();
        assert_eq!(keys, ["added", "changed"]);
    }
}
