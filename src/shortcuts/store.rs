//! The keys the user chose, per application and shortcut id, kept under `$XDG_STATE_HOME` so
//! that a later `BindShortcuts` for known ids needs no dialog and `ListShortcuts` can answer
//! before a session has bound anything.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

use super::trigger::Trigger;

/// One remembered shortcut. A `trigger` of `None` is a shortcut the user left unassigned.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub description: String,
    #[serde(default)]
    pub trigger: Option<String>,
}

impl Saved {
    pub fn new(description: &str, trigger: Option<&Trigger>) -> Self {
        Self {
            description: description.to_owned(),
            trigger: trigger.map(Trigger::xdg),
        }
    }

    pub fn trigger(&self) -> Option<Trigger> {
        self.trigger.as_deref().and_then(Trigger::parse)
    }
}

type Apps = BTreeMap<String, BTreeMap<String, Saved>>;

pub struct Store {
    path: PathBuf,
    /// Serializes read-modify-write cycles of concurrent sessions.
    lock: Mutex<()>,
}

impl Store {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn default_path() -> PathBuf {
        super::state_home().join("xdg-desktop-portal-gpui/global-shortcuts.json")
    }

    fn read(path: &Path) -> Apps {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                // The next `remember` overwrites the file: keep what could not be read.
                let bad = path.with_extension("json.bad");
                match std::fs::rename(path, &bad) {
                    Ok(()) => log::warn!(
                        "unreadable {} moved to {}: {e}",
                        path.display(),
                        bad.display()
                    ),
                    Err(re) => log::warn!(
                        "ignoring unreadable {} ({e}); cannot back it up: {re}",
                        path.display()
                    ),
                }
                Apps::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Apps::new(),
            Err(e) => {
                log::warn!("cannot read {}: {e}", path.display());
                Apps::new()
            }
        }
    }

    /// What `app_id` has saved, by shortcut id.
    pub fn app(&self, app_id: &str) -> BTreeMap<String, Saved> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        Self::read(&self.path).remove(app_id).unwrap_or_default()
    }

    /// Adds or replaces `entries` of `app_id`; other shortcuts of the app stay.
    pub fn remember(
        &self,
        app_id: &str,
        entries: impl IntoIterator<Item = (String, Saved)>,
    ) -> std::io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut apps = Self::read(&self.path);
        apps.entry(app_id.to_owned()).or_default().extend(entries);
        let text = serde_json::to_string_pretty(&apps).map_err(std::io::Error::other)?;
        super::write_atomic(&self.path, &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> (Store, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("portal-gpui-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Store::new(dir.join("state/shortcuts.json")), dir)
    }

    fn saved(description: &str, trigger: Option<&str>) -> Saved {
        Saved::new(description, trigger.and_then(Trigger::parse).as_ref())
    }

    #[test]
    fn assignments_survive_a_restart() {
        let (store, dir) = store("restart");
        assert!(store.app("org.example.App").is_empty());
        store
            .remember(
                "org.example.App",
                [
                    ("toggle".to_owned(), saved("Toggle", Some("Ctrl+Shift+T"))),
                    ("mute".to_owned(), saved("Mute", None)),
                ],
            )
            .unwrap();
        // A new Store over the same file is what the next run of the portal sees.
        let again = Store::new(dir.join("state/shortcuts.json"));
        let app = again.app("org.example.App");
        assert_eq!(
            app["toggle"].trigger().map(|t| t.xdg()),
            Some("CTRL+SHIFT+t".into())
        );
        assert_eq!(app["toggle"].description, "Toggle");
        // Cleared on purpose: known, with no key.
        assert!(app.contains_key("mute"));
        assert_eq!(app["mute"].trigger(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remembering_merges_per_app_and_per_shortcut() {
        let (store, dir) = store("merge");
        store
            .remember("a", [("one".to_owned(), saved("One", Some("CTRL+1")))])
            .unwrap();
        store
            .remember("b", [("one".to_owned(), saved("Other", Some("CTRL+2")))])
            .unwrap();
        store
            .remember("a", [("two".to_owned(), saved("Two", Some("CTRL+3")))])
            .unwrap();
        store
            .remember("a", [("one".to_owned(), saved("One!", Some("ALT+1")))])
            .unwrap();
        let a = store.app("a");
        assert_eq!(a.len(), 2);
        assert_eq!(a["one"].description, "One!");
        assert_eq!(a["one"].trigger.as_deref(), Some("ALT+1"));
        assert_eq!(store.app("b")["one"].description, "Other");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_file_reads_as_empty_and_is_replaced() {
        let (store, dir) = store("damaged");
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::write(dir.join("state/shortcuts.json"), "{ not json").unwrap();
        assert!(store.app("a").is_empty());
        store
            .remember("a", [("one".to_owned(), saved("One", None))])
            .unwrap();
        assert_eq!(store.app("a").len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
