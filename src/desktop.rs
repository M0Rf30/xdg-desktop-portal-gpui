//! Desktop entries: names and icons of apps by desktop ID, and launching them.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use freedesktop_desktop_entry::{DesktopEntry, default_paths, get_languages_from_env};

/// What a dialog shows of an app.
#[derive(Clone, Debug)]
pub struct AppInfo {
    /// Desktop ID without `.desktop`, e.g. `org.gnome.Papers`.
    pub id: String,
    pub name: String,
    pub comment: Option<String>,
    pub icon: Option<PathBuf>,
}

fn locales() -> Vec<String> {
    get_languages_from_env()
}

/// The desktop file of `id` (with or without `.desktop`), searched like the spec says:
/// data dirs in order, and `a-b-c` also as `a/b-c` and `a/b/c` in subdirectories.
pub fn entry(id: &str) -> Option<DesktopEntry> {
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    let file = format!("{id}.desktop");
    let locales = locales();
    default_paths().find_map(|dir| {
        candidates(&dir, &file)
            .into_iter()
            .find(|path| path.is_file())
            .and_then(|path| DesktopEntry::from_path(path, Some(&locales)).ok())
    })
}

fn candidates(dir: &Path, file: &str) -> Vec<PathBuf> {
    let mut paths = vec![dir.join(file)];
    // Every '-' may stand for a directory separator.
    let dashes: Vec<usize> = file.match_indices('-').map(|(i, _)| i).collect();
    for n in 1..=dashes.len().min(3) {
        let mut name = file.to_string();
        for &i in &dashes[..n] {
            name.replace_range(i..=i, "/");
        }
        paths.push(dir.join(name));
    }
    paths
}

/// Name, comment and icon of `id`; the bare ID as name when there is no desktop file.
pub fn app_info(id: &str) -> AppInfo {
    let id = id.strip_suffix(".desktop").unwrap_or(id).to_string();
    let locales = locales();
    match entry(&id) {
        Some(entry) => AppInfo {
            name: entry
                .name(&locales)
                .map(|n| n.into_owned())
                .unwrap_or_else(|| id.clone()),
            comment: entry.comment(&locales).map(|c| c.into_owned()),
            icon: entry.icon().and_then(|icon| icon_path(icon, 64)),
            id,
        },
        None => AppInfo {
            name: id.clone(),
            comment: None,
            icon: icon_path(&id, 64),
            id,
        },
    }
}

/// The file of an icon: `name` itself when it is an absolute path, else looked up in the
/// icon theme (the GTK setting when there is one, then hicolor).
pub fn icon_path(name: &str, size: u16) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return path.is_file().then(|| path.to_path_buf());
    }
    let theme = freedesktop_icons::default_theme_gtk();
    let mut lookup = freedesktop_icons::lookup(name).with_size(size).with_cache();
    if let Some(theme) = theme.as_deref() {
        lookup = lookup.with_theme(theme);
    }
    lookup.find()
}

/// Starts the app `id` with `uris`, in a transient systemd scope of its own so that it
/// outlives this process, with `activation_token` for focus.
pub fn launch(id: &str, uris: &[&str], activation_token: Option<&str>) -> std::io::Result<()> {
    let entry = entry(id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no desktop file for {id}"),
        )
    })?;
    let args = entry
        .parse_exec_with_uris(uris, &locales())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let scope = format!(
        "app-{}-{}.scope",
        id.strip_suffix(".desktop")
            .unwrap_or(id)
            .replace(['-', '/'], "_"),
        std::process::id()
            ^ std::time::UNIX_EPOCH
                .elapsed()
                .map_or(0, |d| d.subsec_nanos())
    );
    let mut command = if which("systemd-run") {
        let mut c = Command::new("systemd-run");
        c.args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--unit",
            &scope,
            "--",
        ]);
        c.args(&args);
        c
    } else {
        let mut c = Command::new(&args[0]);
        c.args(&args[1..]);
        c
    };
    if let Some(token) = activation_token {
        command.env("XDG_ACTIVATION_TOKEN", token);
        command.env("DESKTOP_STARTUP_ID", token);
    }
    if let Some(dir) = entry.desktop_entry("Path") {
        command.current_dir(dir);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Reap it; with systemd-run the app itself is not our child.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn which(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// The default app for a MIME type or `x-scheme-handler/…`, from the `mimeapps.list` files
/// in the spec's order (desktop-specific first, config dirs before data dirs).
pub fn default_for(mime: &str) -> Option<String> {
    let desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
        .map(str::to_lowercase)
        .collect();
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let config_dirs = std::env::var("XDG_CONFIG_DIRS").unwrap_or_else(|_| "/etc/xdg".into());
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());

    let mut dirs = vec![config_home];
    dirs.extend(
        config_dirs
            .split(':')
            .filter(|d| !d.is_empty())
            .map(PathBuf::from),
    );
    dirs.push(data_home.join("applications"));
    dirs.extend(
        data_dirs
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| Path::new(d).join("applications")),
    );

    for dir in dirs {
        let names = desktops
            .iter()
            .map(|d| format!("{d}-mimeapps.list"))
            .chain(std::iter::once("mimeapps.list".to_string()));
        for name in names {
            let Ok(text) = std::fs::read_to_string(dir.join(name)) else {
                continue;
            };
            if let Some(id) = default_in(&text, mime) {
                return Some(id);
            }
        }
    }
    None
}

/// The first installed app of `mime` in the `[Default Applications]` group of `text`.
fn default_in(text: &str, mime: &str) -> Option<String> {
    let mut in_defaults = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_defaults = line == "[Default Applications]";
            continue;
        }
        if !in_defaults {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != mime {
            continue;
        }
        return value
            .split(';')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .find(|id| entry(id).is_some())
            .map(|id| id.strip_suffix(".desktop").unwrap_or(id).to_string());
    }
    None
}

/// The human description of a MIME type (`PDF document`) from shared-mime-info, in the
/// first of the user's languages it has.
pub fn mime_description(mime: &str) -> Option<String> {
    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    let text = data_dirs
        .split(':')
        .filter(|d| !d.is_empty())
        .find_map(|d| {
            std::fs::read_to_string(Path::new(d).join("mime").join(format!("{mime}.xml"))).ok()
        })?;
    let comments: Vec<(Option<&str>, &str)> = text
        .split("<comment")
        .skip(1)
        .filter_map(|chunk| {
            let (attrs, rest) = chunk.split_once('>')?;
            let body = rest.split_once("</comment>")?.0;
            let lang = attrs
                .split_once("xml:lang=\"")
                .and_then(|(_, l)| l.split_once('"'))
                .map(|(l, _)| l);
            Some((lang, body))
        })
        .collect();
    // shared-mime-info tags mostly by language alone ("it"), the environment by region ("it_IT").
    let wanted: Vec<String> = locales()
        .into_iter()
        .flat_map(|l| {
            let tag = l.split(['.', '@']).next().unwrap_or_default().to_owned();
            let language = tag.split('_').next().unwrap_or_default().to_owned();
            [tag, language]
        })
        .collect();
    wanted
        .iter()
        .find_map(|l| comments.iter().find(|(lang, _)| *lang == Some(l.as_str())))
        .or_else(|| comments.iter().find(|(lang, _)| lang.is_none()))
        .map(|(_, body)| unescape(body))
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Makes `id` the default for `mime` in the user's `mimeapps.list`, keeping everything else.
pub fn set_default(mime: &str, id: &str) -> std::io::Result<()> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no HOME"))?;
    set_default_in(&config_home, mime, id)
}

/// [`set_default`] for the config directory `config_home`.
fn set_default_in(config_home: &Path, mime: &str, id: &str) -> std::io::Result<()> {
    let link = config_home.join("mimeapps.list");
    let text = match std::fs::read_to_string(&link) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    std::fs::create_dir_all(config_home)?;
    // A symlinked list (dotfile managers) is updated in place, not replaced by a plain file.
    let path = match std::fs::canonicalize(&link) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => link,
        Err(e) => return Err(e),
    };
    let updated = with_default(&text, mime, &format!("{id}.desktop"));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let tmp = path.with_extension(format!("list.{}.{nanos}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let written = std::io::Write::write_all(&mut file, updated.as_bytes()).and_then(|()| {
        if let Ok(meta) = std::fs::metadata(&path) {
            file.set_permissions(meta.permissions())?;
        }
        drop(file);
        std::fs::rename(&tmp, &path)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// `text` with `mime=desktop_file` as the only entry for `mime` in `[Default Applications]`.
fn with_default(text: &str, mime: &str, desktop_file: &str) -> String {
    let entry = format!("{mime}={desktop_file};");
    let mut out = Vec::new();
    let mut in_defaults = false;
    let mut written = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_defaults && !written {
                out.push(entry.clone());
                written = true;
            }
            in_defaults = trimmed == "[Default Applications]";
        } else if in_defaults
            && trimmed
                .split_once('=')
                .is_some_and(|(k, _)| k.trim() == mime)
        {
            if !written {
                out.push(entry.clone());
                written = true;
            }
            continue;
        }
        out.push(line.to_string());
    }
    if !written {
        if !in_defaults {
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push(String::new());
            }
            out.push("[Default Applications]".to_string());
        }
        out.push(entry);
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_replaces_only_its_type() {
        let text = "[Added Associations]\ntext/plain=a.desktop;\n\n[Default Applications]\ntext/plain=b.desktop;\nimage/png=c.desktop;\n";
        assert_eq!(
            with_default(text, "text/plain", "z.desktop"),
            "[Added Associations]\ntext/plain=a.desktop;\n\n[Default Applications]\ntext/plain=z.desktop;\nimage/png=c.desktop;\n"
        );
        assert_eq!(
            with_default("", "image/png", "z.desktop"),
            "[Default Applications]\nimage/png=z.desktop;\n"
        );
        assert_eq!(
            with_default("[Added Associations]\nx=y\n", "image/png", "z.desktop"),
            "[Added Associations]\nx=y\n\n[Default Applications]\nimage/png=z.desktop;\n"
        );
    }

    use super::*;

    #[test]
    fn dashes_map_to_subdirectories() {
        let paths = candidates(Path::new("/a"), "kde-foo-bar.desktop");
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/a/kde-foo-bar.desktop"),
                PathBuf::from("/a/kde/foo-bar.desktop"),
                PathBuf::from("/a/kde/foo/bar.desktop"),
            ]
        );
    }

    #[test]
    fn set_default_writes_through_a_symlink_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("xdpg-mime-{}", std::process::id()));
        let real = dir.join("dotfiles");
        let config = dir.join("config");
        std::fs::create_dir_all(&real).expect("dir");
        std::fs::create_dir_all(&config).expect("dir");
        std::fs::write(real.join("mimeapps.list"), "[Default Applications]\n").expect("write");
        std::os::unix::fs::symlink(real.join("mimeapps.list"), config.join("mimeapps.list"))
            .expect("link");
        set_default_in(&config, "text/plain", "z").expect("set");
        assert!(config.join("mimeapps.list").is_symlink());
        assert_eq!(
            std::fs::read_to_string(real.join("mimeapps.list")).expect("read"),
            "[Default Applications]\ntext/plain=z.desktop;\n"
        );
        assert_eq!(std::fs::read_dir(&real).expect("ls").count(), 1);
        assert_eq!(std::fs::read_dir(&config).expect("ls").count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
