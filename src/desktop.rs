//! Desktop entries: names and icons of apps by desktop ID, and launching them.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use freedesktop_desktop_entry::{DesktopEntry, default_paths, get_languages_from_env};
use gpui::ImageDecoder as _;

mod icon_theme;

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

/// The file of an icon: `name` itself when it is an absolute path to an image the dialogs can
/// draw, else looked up by [`icon_theme::find`] in the icon theme the Settings portal publishes
/// (the user's file, Mandara, GTK, KDE), the themes it inherits and `hicolor`, else among the
/// loose icons.
pub fn icon_path(name: &str, size: u16) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() {
        let drawable = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                // The decoder `img` uses unless the application installs another; it draws SVG
                // itself.
                gpui::DefaultImageDecoder
                    .extensions()
                    .iter()
                    .chain(&["svg"])
                    .any(|known| known.eq_ignore_ascii_case(extension))
            });
        return (drawable && path.is_file()).then(|| path.to_path_buf());
    }
    icon_theme::find(
        &icon_theme::Roots::from_env(),
        name,
        size,
        crate::config::snapshot().icon_theme.as_deref(),
    )
}

/// Starts the app `id` with `uris`, with `activation_token` for focus. A D-Bus activatable
/// app is asked over the bus (`org.freedesktop.Application`); one that cannot be, and every
/// other app, runs its `Exec` line in a transient systemd scope of its own so that it
/// outlives this process, inside the user's terminal when it has `Terminal=true`. Fails
/// when nothing could start it.
pub fn launch(id: &str, uris: &[&str], activation_token: Option<&str>) -> std::io::Result<()> {
    let entry = entry(id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no desktop file for {id}"),
        )
    })?;
    let bare = id.strip_suffix(".desktop").unwrap_or(id);
    if flag(&entry, "DBusActivatable") {
        match activate(bare, uris, activation_token) {
            Ok(()) => return Ok(()),
            Err(e) => log::debug!("cannot activate {bare} over D-Bus, running it instead: {e}"),
        }
    }
    let mut args = entry
        .parse_exec_with_uris(uris, &locales())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    if args.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{bare} has no command to run"),
        ));
    }
    if flag(&entry, "Terminal") {
        args = terminal_argv(&args, std::env::var("TERMINAL").ok().as_deref(), which).ok_or_else(
            || {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("{bare} needs a terminal and none could be found"),
                )
            },
        )?;
    }
    run(bare, &entry, &args, activation_token)
}

/// Runs `args`, the non-empty command line of the app `id` with the desktop entry `entry`: in
/// a transient systemd scope when there is `systemd-run`, else directly, in the entry's
/// `Path`, with `activation_token` for focus.
pub fn run(
    id: &str,
    entry: &DesktopEntry,
    args: &[String],
    activation_token: Option<&str>,
) -> std::io::Result<()> {
    let bare = id.strip_suffix(".desktop").unwrap_or(id);
    let scope = format!(
        "app-{}-{}.scope",
        bare.replace(['-', '/'], "_"),
        std::process::id()
            ^ std::time::UNIX_EPOCH
                .elapsed()
                .map_or(0, |d| d.subsec_nanos())
    );
    spawn_reaped(&mut command_for(
        args,
        which("systemd-run").then_some(scope.as_str()),
        activation_token,
        entry.desktop_entry("Path"),
    ))
}

/// The command [`run`] spawns; `scope` is the systemd unit to put it in, if any.
fn command_for(
    args: &[String],
    scope: Option<&str>,
    activation_token: Option<&str>,
    dir: Option<&str>,
) -> Command {
    let mut command = match scope {
        Some(scope) => {
            let mut c = Command::new("systemd-run");
            c.args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--unit",
                scope,
                "--",
            ]);
            c.args(args);
            c
        }
        None => {
            let mut c = Command::new(&args[0]);
            c.args(&args[1..]);
            c
        }
    };
    if let Some(token) = activation_token {
        command.env("XDG_ACTIVATION_TOKEN", token);
        command.env("DESKTOP_STARTUP_ID", token);
    }
    // An empty `Path=` (KDE's menu editor writes it) is unset, as to GLib.
    if let Some(dir) = dir.filter(|d| !d.is_empty()) {
        command.current_dir(dir);
    }
    command
}

/// How long [`spawn_reaped`] waits to see whether the command fails right away.
const EARLY_EXIT: std::time::Duration = std::time::Duration::from_millis(250);

/// Starts `command` with no terminal and reaps it in the background; with systemd-run the app
/// itself is not our child. A command that exits unsuccessfully within [`EARLY_EXIT`] (a
/// missing user manager, a bad unit, an app that dies at once) is an error.
fn spawn_reaped(command: &mut Command) -> std::io::Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait());
    });
    match rx.recv_timeout(EARLY_EXIT) {
        Ok(Ok(status)) if !status.success() => Err(std::io::Error::other(format!(
            "the command exited at once with {status}"
        ))),
        Ok(Err(e)) => Err(e),
        _ => Ok(()),
    }
}

/// Whether the boolean key `key` of the desktop entry is `true`.
fn flag(entry: &DesktopEntry, key: &str) -> bool {
    entry.desktop_entry(key) == Some("true")
}

/// The object path of the `org.freedesktop.Application` interface of the app with the D-Bus
/// name `name`: dots become slashes and dashes underscores, as the Desktop Entry spec says.
pub fn application_path(name: &str) -> String {
    format!("/{}", name.replace('.', "/").replace('-', "_"))
}

/// Asks the app whose well-known name is its desktop ID to open `uris` (or just to show
/// itself when there are none), passing the activation token as platform data.
fn activate(name: &str, uris: &[&str], activation_token: Option<&str>) -> zbus::Result<()> {
    use std::collections::HashMap;

    use zbus::Variant;

    let mut platform: HashMap<&str, Variant<'_>> = HashMap::new();
    if let Some(token) = activation_token {
        platform.insert("activation-token", Variant::from(token));
        platform.insert("desktop-startup-id", Variant::from(token));
    }
    futures::executor::block_on(async {
        let connection = zbus::Connection::session().await?;
        let proxy = zbus::Proxy::new(
            &connection,
            name.to_owned(),
            application_path(name),
            "org.freedesktop.Application",
        )
        .await?;
        if uris.is_empty() {
            proxy.call::<_, _, ()>("Activate", &(platform,)).await
        } else {
            proxy.call::<_, _, ()>("Open", &(uris, platform)).await
        }
    })
}

/// How each terminal takes the command to run: what goes between its name and the command.
const TERMINALS: &[(&str, &[&str])] = &[
    ("kitty", &[]),
    ("foot", &[]),
    ("alacritty", &["-e"]),
    ("wezterm", &["start", "--"]),
    ("gnome-terminal", &["--"]),
    ("konsole", &["-e"]),
    ("xterm", &["-e"]),
];

/// `args` wrapped in a terminal: `xdg-terminal-exec`, else the user's `$TERMINAL` (`env`),
/// else the first known terminal for which `available` holds. `None` when there is none.
fn terminal_argv(
    args: &[String],
    env: Option<&str>,
    available: impl Fn(&str) -> bool,
) -> Option<Vec<String>> {
    let wrap = |terminal: &[&str], flags: &[&str]| {
        terminal
            .iter()
            .chain(flags)
            .map(|s| s.to_string())
            .chain(args.iter().cloned())
            .collect::<Vec<_>>()
    };
    if available("xdg-terminal-exec") {
        return Some(wrap(&["xdg-terminal-exec"], &[]));
    }
    if let Some(words) = env
        .map(|e| e.split_whitespace().collect::<Vec<_>>())
        .filter(|w| !w.is_empty() && available(w[0]))
    {
        let name = Path::new(words[0])
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(words[0]);
        // An unknown terminal gets `-e`, which most take.
        let flags = TERMINALS
            .iter()
            .find(|(known, _)| *known == name)
            .map_or(&["-e"][..], |(_, flags)| flags);
        return Some(wrap(&words, flags));
    }
    TERMINALS
        .iter()
        .find(|(name, _)| available(name))
        .map(|(name, flags)| wrap(&[name], flags))
}

fn which(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// The default app for a MIME type or `x-scheme-handler/…`, from the `mimeapps.list` files
/// in the spec's order (desktop-specific first, config dirs before data dirs). With none set,
/// an app associated with the type, as GLib falls back.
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

    for dir in &dirs {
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
    let texts = dirs.iter().map(|dir| {
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        (read("mimeapps.list"), read("mimeinfo.cache"))
    });
    associated_in(texts, mime, |id| entry(id).is_some())
}

/// The desktop IDs listed for `mime` in the group `group` of `text`.
fn listed<'a>(text: &'a str, group: &'a str, mime: &'a str) -> impl Iterator<Item = &'a str> {
    let mut in_group = false;
    text.lines()
        .map(str::trim)
        .filter_map(move |line| {
            if line.starts_with('[') {
                in_group = line == group;
                return None;
            }
            let (key, value) = line.split_once('=')?;
            (in_group && key.trim() == mime).then_some(value)
        })
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

fn bare_id(id: &str) -> String {
    id.strip_suffix(".desktop").unwrap_or(id).to_string()
}

/// The first installed app of `mime` in the `[Default Applications]` group of `text`.
fn default_in(text: &str, mime: &str) -> Option<String> {
    listed(text, "[Default Applications]", mime)
        .find(|id| entry(id).is_some())
        .map(bare_id)
}

/// The first installed app associated with `mime`. `dirs` holds the `mimeapps.list` and
/// `mimeinfo.cache` of every directory, the most important first: an added association
/// counts before the cache of its directory, and a removed one hides the app from that
/// cache and from every later directory.
fn associated_in(
    dirs: impl IntoIterator<Item = (String, String)>,
    mime: &str,
    installed: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut removed: HashSet<String> = HashSet::new();
    for (list, cache) in dirs {
        let added = listed(&list, "[Added Associations]", mime)
            .find(|id| !removed.contains(*id) && installed(id));
        if let Some(id) = added {
            return Some(bare_id(id));
        }
        removed.extend(listed(&list, "[Removed Associations]", mime).map(str::to_owned));
        let cached =
            listed(&cache, "[MIME Cache]", mime).find(|id| !removed.contains(*id) && installed(id));
        if let Some(id) = cached {
            return Some(bare_id(id));
        }
    }
    None
}

/// The human description of a MIME type (`PDF document`) from shared-mime-info, in the
/// first of the user's languages it has.
pub fn mime_description(mime: &str) -> Option<String> {
    // The type comes from the app and becomes a path: only `media/subtype` names pass.
    let (media, subtype) = mime.split_once('/')?;
    let name_ok = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._".contains(&b))
    };
    if !name_ok(media) || !name_ok(subtype) {
        return None;
    }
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
    // A desktop-specific list that already sets the type beats the generic one in
    // `default_for`, so it is the one to update.
    let link = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty() && !d.contains('/'))
        .map(|d| config_home.join(format!("{}-mimeapps.list", d.to_lowercase())))
        .find(|path| std::fs::read_to_string(path).is_ok_and(|text| defines_default(&text, mime)))
        .unwrap_or_else(|| config_home.join("mimeapps.list"));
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

/// Whether `[Default Applications]` of `text` has a line for `mime`.
fn defines_default(text: &str, mime: &str) -> bool {
    let mut in_defaults = false;
    text.lines().map(str::trim).any(|line| {
        if line.starts_with('[') {
            in_defaults = line == "[Default Applications]";
            return false;
        }
        in_defaults
            && line
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == mime)
    })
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
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_absolute_icon_is_a_file_the_dialogs_can_draw() {
        let dir = std::env::temp_dir().join(format!("xdpg-abs-icon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        for file in ["a.png", "b.SVG", "c.xpm", "d"] {
            std::fs::write(dir.join(file), "").expect("write");
        }
        let icon = |file: &str| icon_path(dir.join(file).to_str().expect("utf-8"), 64);
        assert_eq!(icon("a.png"), Some(dir.join("a.png")));
        assert_eq!(icon("b.SVG"), Some(dir.join("b.SVG")));
        assert_eq!(icon("c.xpm"), None);
        assert_eq!(icon("d"), None);
        assert_eq!(icon("missing.png"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mime_types_that_are_not_names_read_no_file() {
        for hostile in [
            "../../etc/passwd",
            "text/../../x",
            "text/.hidden",
            "/abs",
            "text",
            "",
        ] {
            assert_eq!(mime_description(hostile), None, "{hostile}");
        }
    }

    #[test]
    fn terminals_are_tried_in_order_with_their_own_flags() {
        let app = argv(&["htop", "-d", "5"]);
        let only = |names: &'static [&'static str]| move |p: &str| names.contains(&p);
        assert_eq!(
            terminal_argv(&app, Some("kitty"), only(&["xdg-terminal-exec", "kitty"])),
            Some(argv(&["xdg-terminal-exec", "htop", "-d", "5"]))
        );
        assert_eq!(
            terminal_argv(&app, Some("wezterm"), only(&["wezterm", "xterm"])),
            Some(argv(&["wezterm", "start", "--", "htop", "-d", "5"]))
        );
        assert_eq!(
            terminal_argv(
                &app,
                Some("/opt/bin/foot --server"),
                only(&["/opt/bin/foot"])
            ),
            Some(argv(&["/opt/bin/foot", "--server", "htop", "-d", "5"]))
        );
        assert_eq!(
            terminal_argv(&app, Some("mine"), only(&["mine"])),
            Some(argv(&["mine", "-e", "htop", "-d", "5"]))
        );
        // $TERMINAL naming something missing falls through to the known list.
        assert_eq!(
            terminal_argv(&app, Some("gone"), only(&["konsole", "xterm"])),
            Some(argv(&["konsole", "-e", "htop", "-d", "5"]))
        );
        assert_eq!(
            terminal_argv(&app, None, only(&["gnome-terminal"])),
            Some(argv(&["gnome-terminal", "--", "htop", "-d", "5"]))
        );
        assert_eq!(terminal_argv(&app, Some(""), only(&[])), None);
    }

    #[test]
    fn application_paths_follow_the_desktop_entry_spec() {
        assert_eq!(application_path("org.gnome.Papers"), "/org/gnome/Papers");
        assert_eq!(application_path("org.my-app.Main"), "/org/my_app/Main");
    }
    #[test]
    fn without_a_default_an_associated_app_is_picked() {
        const MIME: &str = "x-scheme-handler/mailto";
        let pick = |dirs: &[(&str, &str)]| {
            let dirs = dirs.iter().map(|(l, c)| (l.to_string(), c.to_string()));
            associated_in(dirs, MIME, |id| id != "gone.desktop")
        };
        let cache = "[MIME Cache]\nx-scheme-handler/mailto=gone.desktop;a.desktop;b.desktop;\n";
        assert_eq!(pick(&[("", cache)]), Some("a".into()));
        let added = "[Added Associations]\nx-scheme-handler/mailto=gone.desktop;b.desktop;\n";
        assert_eq!(pick(&[("", ""), (added, cache)]), Some("b".into()));
        let removed = "[Removed Associations]\nx-scheme-handler/mailto=a.desktop;\n";
        assert_eq!(pick(&[(removed, ""), ("", cache)]), Some("b".into()));
        let removed_b = "[Removed Associations]\nx-scheme-handler/mailto=a.desktop;b.desktop;\n";
        assert_eq!(pick(&[(removed_b, ""), (added, cache)]), None);
    }

    #[test]
    fn commands_run_in_a_scope_when_there_is_one() {
        let args = argv(&["mail", "-compose", "mailto:"]);
        let words = |c: &Command| {
            std::iter::once(c.get_program())
                .chain(c.get_args())
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let direct = command_for(&args, None, None, Some(""));
        assert_eq!(words(&direct), args);
        assert_eq!(direct.get_current_dir(), None);
        assert_eq!(direct.get_envs().count(), 0);

        let scoped = command_for(&args, Some("app-mail-1.scope"), Some("t"), Some("/opt"));
        assert_eq!(
            words(&scoped),
            argv(&[
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--unit",
                "app-mail-1.scope",
                "--",
                "mail",
                "-compose",
                "mailto:",
            ])
        );
        assert_eq!(scoped.get_current_dir(), Some(Path::new("/opt")));
        assert_eq!(scoped.get_envs().count(), 2);
    }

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
