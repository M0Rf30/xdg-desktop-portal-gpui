//! The dialog's sidebar: the recent files, the home folder, the user's folders
//! (`user-dirs.dirs`), GTK bookmarks and mounted volumes ([`mounts`]); and the folder each app
//! used last.

use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;
use rust_i18n::t;

use super::mounts::{self, Volume};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Places,
    Bookmarks,
    Devices,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Not a folder: the files used recently, from every folder.
    Recent,
    Home,
    Desktop,
    Documents,
    Download,
    Music,
    Pictures,
    Videos,
    Bookmark,
    Volume,
    /// A network share or another FUSE mount.
    Network,
    Root,
}

impl Kind {
    /// The name of the SVG in `assets/icons`.
    pub fn icon(self) -> &'static str {
        match self {
            Kind::Recent => "files-recent",
            Kind::Home => "files-home",
            Kind::Desktop => "files-desktop",
            Kind::Documents => "files-documents",
            Kind::Download => "files-download",
            Kind::Music => "files-music",
            Kind::Pictures => "files-pictures",
            Kind::Videos => "files-videos",
            Kind::Bookmark => "files-bookmark",
            Kind::Volume => "files-drive",
            Kind::Network => "files-network",
            Kind::Root => "files-computer",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub name: String,
    pub path: PathBuf,
    pub kind: Kind,
    pub section: Section,
}

/// The user folders the sidebar offers, in order, by their `user-dirs.dirs` key.
const USER_DIRS: &[(&str, Kind)] = &[
    ("DESKTOP", Kind::Desktop),
    ("DOCUMENTS", Kind::Documents),
    ("DOWNLOAD", Kind::Download),
    ("MUSIC", Kind::Music),
    ("PICTURES", Kind::Pictures),
    ("VIDEOS", Kind::Videos),
];

/// The user's home folder.
pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn config_home(home: &Path) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
}

/// Every place there is to show, reading the disk: call it off the UI thread.
/// `home_name` is the translated label of the home folder and `root_name` of `/`; with a
/// `recent_name` the places start with the recent files.
pub fn load(home_name: &str, root_name: &str, recent_name: Option<&str>) -> Vec<Place> {
    let home = home();
    let config = config_home(&home);
    let user_dirs = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
    let bookmarks = std::fs::read_to_string(config.join("gtk-3.0").join("bookmarks"))
        .or_else(|_| std::fs::read_to_string(home.join(".gtk-bookmarks")))
        .unwrap_or_default();
    let user = std::env::var("USER").unwrap_or_default();
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let owner = mounts::Owner {
        user: &user,
        home: &home,
        runtime_dir: runtime_dir.as_deref(),
    };
    let mounted = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    let volumes = mounts::volumes(
        &mounts::parse_mountinfo(&String::from_utf8_lossy(&mounted)),
        &owner,
        subfolders,
        |share, server| {
            t!("file_chooser.network_share", share = share, server = server).into_owned()
        },
    );
    assemble(
        &home,
        home_name,
        root_name,
        recent_name,
        &parse_user_dirs(&user_dirs, &home),
        &parse_bookmarks(&bookmarks),
        volumes,
        |p| p.is_dir(),
    )
}

/// The folders inside `root`: what GVfs has mounted, in its FUSE folder.
fn subfolders(root: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

#[allow(clippy::too_many_arguments)]
fn assemble(
    home: &Path,
    home_name: &str,
    root_name: &str,
    recent_name: Option<&str>,
    user_dirs: &[(String, PathBuf)],
    bookmarks: &[(PathBuf, Option<String>)],
    volumes: Vec<Volume>,
    is_dir: impl Fn(&Path) -> bool,
) -> Vec<Place> {
    let mut places: Vec<Place> = recent_name
        .map(|name| Place {
            name: name.to_owned(),
            path: PathBuf::new(),
            kind: Kind::Recent,
            section: Section::Places,
        })
        .into_iter()
        .collect();
    places.push(Place {
        name: home_name.to_owned(),
        path: home.to_path_buf(),
        kind: Kind::Home,
        section: Section::Places,
    });
    for (key, kind) in USER_DIRS {
        if let Some((_, path)) = user_dirs.iter().find(|(k, _)| k == key)
            && is_dir(path)
        {
            places.push(Place {
                name: base_name(path),
                path: path.clone(),
                kind: *kind,
                section: Section::Places,
            });
        }
    }
    let shown = |places: &[Place], path: &Path| places.iter().any(|p| p.path == path);
    for (path, label) in bookmarks {
        if is_dir(path) && !shown(&places, path) {
            places.push(Place {
                name: label.clone().unwrap_or_else(|| base_name(path)),
                path: path.clone(),
                kind: Kind::Bookmark,
                section: Section::Bookmarks,
            });
        }
    }
    for volume in volumes {
        if !shown(&places, &volume.path) {
            places.push(Place {
                name: volume.name,
                path: volume.path,
                kind: if volume.network {
                    Kind::Network
                } else {
                    Kind::Volume
                },
                section: Section::Devices,
            });
        }
    }
    places.push(Place {
        name: root_name.to_owned(),
        path: PathBuf::from("/"),
        kind: Kind::Root,
        section: Section::Devices,
    });
    places
}

fn base_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// `XDG_DOWNLOAD_DIR="$HOME/Downloads"` lines as `("DOWNLOAD", "/home/me/Downloads")`.
/// A folder set to `$HOME` itself is how the file says "none", and is left out.
pub fn parse_user_dirs(text: &str, home: &Path) -> Vec<(String, PathBuf)> {
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.trim().split_once('=')?;
            let key = key.strip_prefix("XDG_")?.strip_suffix("_DIR")?;
            let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
            let path = match value.strip_prefix("$HOME") {
                Some(rest) => PathBuf::from(format!("{}{rest}", home.display())),
                None => PathBuf::from(value),
            };
            let path = PathBuf::from(unescape(&path.to_string_lossy()));
            (path.is_absolute() && path != home).then(|| (key.to_owned(), path))
        })
        .collect()
}

/// The file stores shell-quoted text: `\"`, `\\`, `\$` and `` \` `` stand for the character.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some(next @ ('"' | '\\' | '$' | '`'))) => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// `file:///some/path Label` lines of a GTK bookmarks file, as `(path, label)`. Bookmarks of
/// other schemes (sftp, smb) cannot be shown.
pub fn parse_bookmarks(text: &str) -> Vec<(PathBuf, Option<String>)> {
    text.lines()
        .filter_map(|line| {
            let (uri, label) = match line.trim().split_once(' ') {
                Some((uri, label)) => (uri, Some(label.trim()).filter(|l| !l.is_empty())),
                None => (line.trim(), None),
            };
            let path = uri.strip_prefix("file://")?;
            let path = percent_decode_str(path).decode_utf8().ok()?;
            Some((PathBuf::from(path.as_ref()), label.map(str::to_owned)))
        })
        .collect()
}

// The folder each app used last

/// Remembers the folder an app saved to or opened from, so the next dialog starts there.
fn memory_file() -> PathBuf {
    let home = home();
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local").join("state"))
        .join(crate::APP_ID)
        .join("file-chooser.toml")
}

fn app_key(app_id: &str) -> &str {
    if app_id.is_empty() { "host" } else { app_id }
}

/// The folder `app_id` last chose in, if it is still there.
pub fn last_folder(app_id: &str) -> Option<PathBuf> {
    let table: toml::Table = std::fs::read_to_string(memory_file()).ok()?.parse().ok()?;
    let path = PathBuf::from(table.get("folders")?.get(app_key(app_id))?.as_str()?);
    path.is_dir().then_some(path)
}

/// Records `folder` as where `app_id` chose last. Failing to write is not worth telling
/// anyone: the dialog just opens at the home folder next time.
pub fn remember_folder(app_id: &str, folder: &Path) {
    let Some(text) = folder.to_str() else {
        return;
    };
    remember_folder_in(&memory_file(), app_id, text);
}

/// Serialises the read-modify-write of the memory file, so that two dialogs closing at
/// once do not drop each other's folder.
static MEMORY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// [`remember_folder`] for the memory file `file`. The new table goes to a temporary file
/// next to it and is renamed over it, so a crash never leaves a truncated table behind.
fn remember_folder_in(file: &Path, app_id: &str, text: &str) {
    let _guard = MEMORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut table: toml::Table = std::fs::read_to_string(file)
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or_default();
    let folders = table
        .entry("folders")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let Some(folders) = folders.as_table_mut() {
        folders.insert(
            app_key(app_id).to_owned(),
            toml::Value::String(text.to_owned()),
        );
    }
    let written = file
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            let temporary = file.with_extension("toml.tmp");
            std::fs::write(&temporary, table.to_string())
                .and_then(|()| std::fs::rename(&temporary, file))
                .inspect_err(|_| {
                    let _ = std::fs::remove_file(&temporary);
                })
        });
    if let Err(e) = written {
        log::debug!("cannot remember the folder in {}: {e}", file.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_memories_all_survive_and_leave_no_temporary() {
        let dir = std::env::temp_dir().join(format!("xdpg-places-{}", std::process::id()));
        let file = dir.join("state").join("file-chooser.toml");
        std::thread::scope(|scope| {
            for i in 0..16 {
                let file = &file;
                scope.spawn(move || remember_folder_in(file, &format!("app{i}"), "/tmp"));
            }
        });
        let table: toml::Table = std::fs::read_to_string(&file).unwrap().parse().unwrap();
        assert_eq!(table["folders"].as_table().unwrap().len(), 16);
        let leftovers = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_dirs_expand_home_and_skip_unset_ones() {
        let home = Path::new("/home/me");
        let text = "# comment\n\
                    XDG_DESKTOP_DIR=\"$HOME/Scrivania\"\n\
                    XDG_DOWNLOAD_DIR=\"/data/dl \\\"x\\\"\"\n\
                    XDG_TEMPLATES_DIR=\"$HOME\"\n\
                    XDG_MUSIC_DIR=\"relative\"\n\
                    garbage\n";
        assert_eq!(
            parse_user_dirs(text, home),
            [
                ("DESKTOP".to_owned(), PathBuf::from("/home/me/Scrivania")),
                ("DOWNLOAD".to_owned(), PathBuf::from("/data/dl \"x\"")),
            ]
        );
    }

    #[test]
    fn bookmarks_decode_paths_and_keep_labels() {
        let text = "file:///home/me/My%20Docs\n\
                    file:///srv/data Data \"disk\"\n\
                    sftp://host/dir Remote\n\
                    \n\
                    file:///tmp/\n";
        assert_eq!(
            parse_bookmarks(text),
            [
                (PathBuf::from("/home/me/My Docs"), None),
                (PathBuf::from("/srv/data"), Some("Data \"disk\"".to_owned())),
                (PathBuf::from("/tmp/"), None),
            ]
        );
    }

    #[test]
    fn places_come_in_sections_without_repeats_or_missing_folders() {
        let home = Path::new("/home/me");
        let user = vec![
            ("DOWNLOAD".to_owned(), PathBuf::from("/home/me/Downloads")),
            ("DESKTOP".to_owned(), PathBuf::from("/home/me/Gone")),
        ];
        let bookmarks = vec![
            (PathBuf::from("/home/me/Downloads"), None),
            (PathBuf::from("/srv/data"), Some("Data".to_owned())),
            (PathBuf::from("/srv/missing"), None),
        ];
        let volume = |path: &str, name: &str, network| Volume {
            path: PathBuf::from(path),
            name: name.to_owned(),
            network,
        };
        let places = assemble(
            home,
            "Home",
            "File System",
            Some("Recent"),
            &user,
            &bookmarks,
            vec![
                volume("/run/media/me/USB", "USB", false),
                volume("/srv/data", "Already a bookmark", false),
                volume("/home/me/nas", "NAS", true),
            ],
            |p| p != Path::new("/home/me/Gone") && p != Path::new("/srv/missing"),
        );
        let summary: Vec<(&str, Section)> = places
            .iter()
            .map(|p| (p.name.as_str(), p.section))
            .collect();
        assert_eq!(
            summary,
            [
                ("Recent", Section::Places),
                ("Home", Section::Places),
                ("Downloads", Section::Places),
                ("Data", Section::Bookmarks),
                ("USB", Section::Devices),
                ("NAS", Section::Devices),
                ("File System", Section::Devices),
            ]
        );
        assert_eq!(places[2].kind, Kind::Download);
        assert_eq!(places[0].kind, Kind::Recent);
        assert_eq!(places[5].kind, Kind::Network);
    }
}
