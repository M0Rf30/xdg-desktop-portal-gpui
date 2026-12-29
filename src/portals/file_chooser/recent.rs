//! The recently used files: `$XDG_DATA_HOME/recently-used.xbel`, the XBEL bookmark file GTK,
//! GLib and the file managers share.
//!
//! The dialog lists it as its Recent place and adds what the user chose to it. The file is
//! kept in the form GLib's `GBookmarkFile` writes (what each program that edits it keeps
//! in sync with the others): a `bookmark` per file, with its type, groups, and the
//! applications that used it and how often. Reading ignores what is not part of that model.
//! Writing reads the file again, changes it and replaces it atomically, so no reader ever sees
//! half of it; two programs writing at the same moment can still lose one update, as they
//! can with GTK itself.

use std::{
    ffi::OsString,
    fs::Permissions,
    io::Write,
    os::unix::ffi::OsStringExt,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use futures::channel::mpsc;
use percent_encoding::percent_decode;

use super::{
    listing::{Chunk, Entry, Recent, Want},
    mime::{self, MimeDb},
    paths, places,
};

/// The most bookmarks the file keeps: the ones used least recently go first.
const KEEP: usize = 500;
/// The most files the Recent place lists.
const LISTED: usize = 200;
/// How many entries go in a batch.
const BATCH: usize = 100;
const OWNER: &str = "http://freedesktop.org";
const BOOKMARK_NS: &str = "http://www.freedesktop.org/standards/desktop-bookmarks";
const MIME_NS: &str = "http://www.freedesktop.org/standards/shared-mime-info";

/// An application that used a file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Application {
    name: String,
    exec: String,
    /// Seconds since the epoch.
    modified: i64,
    count: u32,
}

/// One file of the list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Bookmark {
    href: String,
    added: i64,
    modified: i64,
    visited: i64,
    title: Option<String>,
    description: Option<String>,
    mime: Option<String>,
    groups: Vec<String>,
    applications: Vec<Application>,
    /// `(href, type)` of the icon.
    icon: Option<(String, String)>,
    private: bool,
}

impl Bookmark {
    /// Private bookmarks are for the programs that made them.
    fn visible_to(&self, app: &str) -> bool {
        !self.private || self.applications.iter().any(|a| a.name == app)
    }
}

/// The file of recently used files.
pub fn file() -> PathBuf {
    let home = places::home();
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local").join("share"))
        .join("recently-used.xbel")
}

// Reading

/// The bookmarks in `text`, as written by GLib or this module. Text that is not XBEL gives none.
fn parse(text: &str) -> Vec<Bookmark> {
    try_parse(text).unwrap_or_default()
}

/// [`parse`], but `None` for text that is not XBEL, so a writer can tell that apart from an
/// empty list.
fn try_parse(text: &str) -> Option<Vec<Bookmark>> {
    let Ok(document) = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    ) else {
        return None;
    };
    let root = document.root_element();
    if root.tag_name().name() != "xbel" {
        return None;
    }
    let text_of = |node: roxmltree::Node| node.text().unwrap_or_default().trim().to_owned();
    Some(
        named(root, "bookmark")
            .into_iter()
            .filter_map(|node| {
                let href = node.attribute("href")?.to_owned();
                let time = |name| node.attribute(name).and_then(parse_time).unwrap_or(0);
                let mut bookmark = Bookmark {
                    added: time("added"),
                    modified: time("modified"),
                    visited: time("visited"),
                    title: named(node, "title").first().map(|t| text_of(*t)),
                    description: named(node, "desc").first().map(|t| text_of(*t)),
                    href,
                    ..Bookmark::default()
                };
                let metadata = named(node, "info")
                    .into_iter()
                    .flat_map(|info| named(info, "metadata"))
                    .filter(|m| m.attribute("owner") == Some(OWNER));
                for metadata in metadata {
                    for item in metadata.children().filter(|c| c.is_element()) {
                        match item.tag_name().name() {
                            "mime-type" => {
                                bookmark.mime = item.attribute("type").map(str::to_owned)
                            }
                            "private" => bookmark.private = true,
                            "icon" => {
                                bookmark.icon = Some((
                                    item.attribute("href").unwrap_or_default().to_owned(),
                                    item.attribute("type").unwrap_or_default().to_owned(),
                                ));
                            }
                            "groups" => {
                                bookmark.groups.extend(
                                    named(item, "group")
                                        .into_iter()
                                        .map(text_of)
                                        .filter(|g| !g.is_empty()),
                                );
                            }
                            "applications" => {
                                bookmark.applications.extend(
                                    named(item, "application").into_iter().filter_map(|a| {
                                        Some(Application {
                                            name: a.attribute("name")?.to_owned(),
                                            exec: a.attribute("exec")?.to_owned(),
                                            modified: a
                                                .attribute("modified")
                                                .and_then(parse_time)
                                                .unwrap_or(0),
                                            count: a
                                                .attribute("count")
                                                .and_then(|c| c.parse().ok())
                                                .unwrap_or(1),
                                        })
                                    }),
                                );
                            }
                            _ => {}
                        }
                    }
                }
                Some(bookmark)
            })
            .collect(),
    )
}

/// The child elements of `node` called `name`, whatever their namespace.
fn named<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    name: &str,
) -> Vec<roxmltree::Node<'a, 'input>> {
    node.children()
        .filter(|c| c.is_element() && c.tag_name().name() == name)
        .collect()
}

/// The path a `file://` URI names. Other schemes are not files this dialog can list.
fn uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // The host, when there is one, is this machine's name or empty.
    let path = &rest[rest.find('/')?..];
    let bytes: Vec<u8> = percent_decode(path.as_bytes()).collect();
    let path = PathBuf::from(OsString::from_vec(bytes));
    path.is_absolute().then_some(path)
}

/// Reads the recent files into `tx`, blocking until they are all sent; run it on a background
/// executor. These are the ones that still exist and that `app_id` may see, newest first, as
/// entries named by their full path, each with when it was used and the folder it is in. A
/// dropped receiver stops it at the next batch.
pub fn read(
    file: PathBuf,
    app_id: String,
    want: Want,
    db: Arc<MimeDb>,
    home: PathBuf,
    tx: mpsc::UnboundedSender<Chunk>,
) {
    let mut bookmarks = std::fs::read_to_string(&file)
        .map(|text| parse(&text))
        .unwrap_or_default();
    bookmarks.retain(|b| b.visible_to(&app_id));
    bookmarks.sort_by_key(|b| std::cmp::Reverse(b.modified.max(b.visited)));
    let mut batch = Vec::with_capacity(BATCH);
    let mut listed = 0;
    for bookmark in bookmarks {
        if listed == LISTED {
            break;
        }
        if tx.is_closed() {
            return;
        }
        let Some(entry) = entry(&bookmark, want, &db, &home) else {
            continue;
        };
        listed += 1;
        batch.push(entry);
        if batch.len() == BATCH
            && tx
                .unbounded_send(Chunk::Entries(std::mem::take(&mut batch)))
                .is_err()
        {
            return;
        }
    }
    if !batch.is_empty() {
        let _ = tx.unbounded_send(Chunk::Entries(batch));
    }
    let _ = tx.unbounded_send(Chunk::Done);
}

fn entry(bookmark: &Bookmark, want: Want, db: &MimeDb, home: &Path) -> Option<Entry> {
    let path = uri_path(&bookmark.href)?;
    let meta = std::fs::metadata(&path).ok()?;
    if meta.is_dir() {
        return None;
    }
    let name = path.file_name()?;
    let label = name.to_string_lossy();
    let folder = path.parent().unwrap_or(Path::new("/"));
    let folder = match folder.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => folder.display().to_string(),
    };
    Some(Entry {
        hidden: label.starts_with('.'),
        label: label.as_ref().to_owned().into(),
        recent: Some(Recent {
            folder: folder.into(),
            used: bookmark.modified.max(bookmark.visited),
        }),
        is_dir: false,
        size: meta.len(),
        modified: meta.mtime(),
        mime: mime::detect(db, &path, &label, want.sniff_content && meta.is_file()),
        name: path.into_os_string(),
    })
}

// Writing

/// Serialises every access to the file from this process, so that two dialogs closing at
/// once do not drop each other's files.
static FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Adds `paths` to the recent files as used by `app_id` now. Failing to is not worth telling
/// anyone: the files are just not listed.
pub fn remember(app_id: &str, paths: &[PathBuf], db: &MimeDb) {
    let file = file();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    if let Err(e) = remember_in(&file, app_id, paths, db, now) {
        log::debug!("cannot add to {}: {e}", file.display());
    }
}

fn remember_in(
    file: &Path,
    app_id: &str,
    chosen: &[PathBuf],
    db: &MimeDb,
    now: i64,
) -> std::io::Result<()> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Only a missing file is an empty list: rewriting one that cannot be read or parsed would
    // wipe the user's history.
    let mut bookmarks = match std::fs::read_to_string(file) {
        Ok(text) if text.trim().is_empty() => Vec::new(),
        Ok(text) => try_parse(&text).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "not an XBEL file")
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let (name, exec) = launcher(app_id);
    let mut changed = false;
    for path in chosen {
        // A folder is not a document, and a name that is no path cannot be a URI.
        // Neither is a file that is not there (yet): a save is recorded before it is written.
        if !path.is_absolute() || !path.is_file() {
            continue;
        }
        let href = paths::uri(path);
        let index = bookmarks
            .iter()
            .position(|b| b.href == href)
            .unwrap_or_else(|| {
                let label = path.file_name().unwrap_or_default().to_string_lossy();
                bookmarks.push(Bookmark {
                    href,
                    added: now,
                    mime: Some(mime::detect(db, path, &label, true)),
                    ..Bookmark::default()
                });
                bookmarks.len() - 1
            });
        let bookmark = &mut bookmarks[index];
        bookmark.modified = now;
        bookmark.visited = now;
        match bookmark.applications.iter_mut().find(|a| a.name == name) {
            Some(app) => {
                app.modified = now;
                app.count = app.count.saturating_add(1);
                app.exec.clone_from(&exec);
            }
            None => bookmark.applications.push(Application {
                name: name.clone(),
                exec: exec.clone(),
                modified: now,
                count: 1,
            }),
        }
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    if bookmarks.len() > KEEP {
        // Stable, so equal times keep their order and the newest additions stay.
        bookmarks.sort_by_key(|b| std::cmp::Reverse(b.modified.max(b.visited)));
        bookmarks.truncate(KEEP);
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // The list is the user's history: the replacement is as private as the file it
    // replaces, and a new one only the user's to read, as GLib makes it.
    let mode = std::fs::metadata(file).map_or(0o600, |meta| meta.permissions().mode() & 0o777);
    let temporary = file.with_extension("xbel.tmp");
    // One left over from a crash keeps its own mode.
    let _ = std::fs::remove_file(&temporary);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut out| {
            out.write_all(serialize(&bookmarks).as_bytes())?;
            // Set on the file: the umask applies to the mode it is created with.
            out.set_permissions(Permissions::from_mode(mode))
        })
        .and_then(|()| std::fs::rename(&temporary, file))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
}

/// The application's name and the command that opens a file with it. An app that is
/// sandboxed or started by its desktop file is opened from its id; a request from no known
/// app is recorded under the portal's name, with the desktop's way of opening a file.
fn launcher(app_id: &str) -> (String, String) {
    if app_id.is_empty() {
        (crate::APP_ID.to_owned(), "xdg-open %u".to_owned())
    } else {
        (app_id.to_owned(), format!("gtk-launch {app_id} %u"))
    }
}

/// The text of the file, in the layout GLib uses.
fn serialize(bookmarks: &[Bookmark]) -> String {
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <xbel version=\"1.0\"\n      xmlns:bookmark=\"{BOOKMARK_NS}\"\n      xmlns:mime=\"{MIME_NS}\"\n>\n"
    );
    for b in bookmarks {
        out.push_str(&format!(
            "  <bookmark href=\"{}\" added=\"{}\" modified=\"{}\" visited=\"{}\">\n",
            escape(&b.href),
            format_time(b.added),
            format_time(b.modified),
            format_time(b.visited)
        ));
        if let Some(title) = &b.title {
            out.push_str(&format!("    <title>{}</title>\n", escape(title)));
        }
        if let Some(description) = &b.description {
            out.push_str(&format!("    <desc>{}</desc>\n", escape(description)));
        }
        out.push_str(&format!("    <info>\n      <metadata owner=\"{OWNER}\">\n"));
        if let Some(mime) = &b.mime {
            out.push_str(&format!(
                "        <mime:mime-type type=\"{}\"/>\n",
                escape(mime)
            ));
        }
        if !b.groups.is_empty() {
            out.push_str("        <bookmark:groups>\n");
            for group in &b.groups {
                out.push_str(&format!(
                    "          <bookmark:group>{}</bookmark:group>\n",
                    escape(group)
                ));
            }
            out.push_str("        </bookmark:groups>\n");
        }
        if !b.applications.is_empty() {
            out.push_str("        <bookmark:applications>\n");
            for a in &b.applications {
                out.push_str(&format!(
                    "          <bookmark:application name=\"{}\" exec=\"{}\" modified=\"{}\" count=\"{}\"/>\n",
                    escape(&a.name),
                    escape(&a.exec),
                    format_time(a.modified),
                    a.count
                ));
            }
            out.push_str("        </bookmark:applications>\n");
        }
        if let Some((href, kind)) = &b.icon {
            out.push_str(&format!(
                "        <bookmark:icon href=\"{}\" type=\"{}\"/>\n",
                escape(href),
                escape(kind)
            ));
        }
        if b.private {
            out.push_str("        <bookmark:private/>\n");
        }
        out.push_str("      </metadata>\n    </info>\n  </bookmark>\n");
    }
    out.push_str("</xbel>\n");
    out
}

/// Text for an attribute or element content, escaped the way GLib does.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

// Times

/// `2026-12-12T09:30:00Z` for `seconds` since the epoch.
fn format_time(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Seconds since the epoch of an ISO 8601 time as GLib writes it (`2026-12-12T09:30:00Z`);
/// a fraction is dropped and an offset (`+01:00`) applied.
fn parse_time(text: &str) -> Option<i64> {
    let text = text.trim();
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    if text.get(4..5)? != "-" || text.get(7..8)? != "-" || !matches!(text.get(10..11)?, "T" | " ") {
        return None;
    }
    let seconds = days_from_civil(number(0..4)?, number(5..7)?, number(8..10)?) * 86_400
        + number(11..13)? * 3600
        + number(14..16)? * 60
        + number(17..19)?;
    let zone = text
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.as_bytes().first() {
        Some(b'+' | b'-') => {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let hours = zone.get(1..3)?.parse::<i64>().ok()?;
            let minutes = zone
                .get(4..6)
                .and_then(|m| m.parse::<i64>().ok())
                .unwrap_or(0);
            sign * (hours * 3600 + minutes * 60)
        }
        _ => 0,
    };
    Some(seconds - offset)
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date `days` after 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0"
      xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks"
      xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info"
>
  <bookmark href="file:///home/me/My%20Doc.txt" added="2026-01-02T03:04:05Z" modified="2026-01-02T03:04:05Z" visited="2026-01-02T03:04:05Z">
    <title>My &amp; doc</title>
    <info>
      <metadata owner="http://freedesktop.org">
        <mime:mime-type type="text/plain"/>
        <bookmark:groups>
          <bookmark:group>notes</bookmark:group>
        </bookmark:groups>
        <bookmark:applications>
          <bookmark:application name="gedit" exec="&apos;gedit %u&apos;" modified="2026-01-02T03:04:05Z" count="3"/>
        </bookmark:applications>
        <bookmark:private/>
      </metadata>
    </info>
  </bookmark>
</xbel>
"#;

    fn temporary(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xdpg-recent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn times_round_trip_through_the_calendar() {
        assert_eq!(format_time(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_time(1_798_000_000), "2026-12-23T04:26:40Z");
        assert_eq!(parse_time("2026-12-23T04:26:40Z"), Some(1_798_000_000));
        assert_eq!(parse_time("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        assert_eq!(
            parse_time("2026-12-23T05:26:40.5+01:00"),
            Some(1_798_000_000)
        );
        assert_eq!(parse_time("yesterday"), None);
        for seconds in [-1, 951_782_400, 4_102_444_799] {
            assert_eq!(parse_time(&format_time(seconds)), Some(seconds));
        }
    }

    #[test]
    fn a_glib_file_is_read_whole_and_written_back_the_same() {
        let bookmarks = parse(SAMPLE);
        assert_eq!(bookmarks.len(), 1);
        let b = &bookmarks[0];
        assert_eq!(b.href, "file:///home/me/My%20Doc.txt");
        assert_eq!(b.title.as_deref(), Some("My & doc"));
        assert_eq!(b.mime.as_deref(), Some("text/plain"));
        assert_eq!(b.groups, ["notes"]);
        assert!(b.private);
        assert_eq!(
            b.applications,
            [Application {
                name: "gedit".into(),
                exec: "'gedit %u'".into(),
                modified: 1_767_323_045,
                count: 3,
            }]
        );
        assert!(b.visible_to("gedit") && !b.visible_to("other"));
        assert_eq!(serialize(&bookmarks), SAMPLE);
        assert_eq!(
            uri_path(&b.href),
            Some(PathBuf::from("/home/me/My Doc.txt"))
        );
        assert_eq!(uri_path("sftp://host/x"), None);
        assert!(parse("not xml <").is_empty());
    }

    #[test]
    fn choosing_a_file_adds_or_updates_it_and_keeps_the_others() {
        let dir = temporary("add");
        let file = dir.join("share").join("recently-used.xbel");
        let doc = dir.join("a doc.txt");
        std::fs::write(&doc, "x").unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, SAMPLE).unwrap();
        let db = MimeDb::parse("50:text/plain:*.txt\n", "", "");

        remember_in(
            &file,
            "org.example.App",
            &[doc.clone(), dir.clone()],
            &db,
            1_798_000_000,
        )
        .unwrap();
        remember_in(
            &file,
            "org.example.App",
            std::slice::from_ref(&doc),
            &db,
            1_798_000_100,
        )
        .unwrap();

        let bookmarks = parse(&std::fs::read_to_string(&file).unwrap());
        // The other program's file is still there; the folder was not added.
        assert_eq!(bookmarks.len(), 2);
        assert_eq!(bookmarks[0].href, "file:///home/me/My%20Doc.txt");
        let added = &bookmarks[1];
        assert_eq!(added.href, paths::uri(&doc));
        assert_eq!(added.mime.as_deref(), Some("text/plain"));
        assert_eq!(
            (added.added, added.modified),
            (1_798_000_000, 1_798_000_100)
        );
        assert_eq!(
            added.applications,
            [Application {
                name: "org.example.App".into(),
                exec: "gtk-launch org.example.App %u".into(),
                modified: 1_798_000_100,
                count: 2,
            }]
        );
        // No temporary file is left next to it.
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rewriting_the_list_keeps_who_may_read_it() {
        let dir = temporary("mode");
        let file = dir.join("recently-used.xbel");
        let doc = dir.join("a.txt");
        std::fs::write(&doc, "x").unwrap();
        let db = MimeDb::parse("50:text/plain:*.txt\n", "", "");
        let mode = || std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        let add = || remember_in(&file, "app", std::slice::from_ref(&doc), &db, 100).unwrap();

        add();
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&file, Permissions::from_mode(0o640)).unwrap();
        add();
        assert_eq!(mode(), 0o640);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_list_has_existing_files_newest_first_with_their_folders() {
        let dir = temporary("read");
        let (old, new) = (dir.join("old.txt"), dir.join("new.txt"));
        std::fs::write(&old, "x").unwrap();
        std::fs::write(&new, "x").unwrap();
        let file = dir.join("recently-used.xbel");
        let db = MimeDb::parse("50:text/plain:*.txt\n", "", "");
        remember_in(&file, "app", &[old], &db, 100).unwrap();
        remember_in(&file, "app", &[new], &db, 200).unwrap();
        remember_in(&file, "app", &[dir.join("gone.txt")], &db, 300).unwrap();
        std::fs::remove_file(dir.join("gone.txt")).ok();

        let want = Want {
            dirs_only: false,
            sniff_content: false,
        };
        let (tx, mut rx) = mpsc::unbounded();
        read(file, "app".into(), want, Arc::new(db), dir.clone(), tx);
        let mut entries = Vec::new();
        while let Some(chunk) = futures::executor::block_on(futures::StreamExt::next(&mut rx)) {
            match chunk {
                Chunk::Entries(batch) => entries.extend(batch),
                Chunk::Done => break,
                Chunk::Failed(e) => panic!("{e}"),
            }
        }
        let seen: Vec<(&str, i64, Option<&str>)> = entries
            .iter()
            .map(|e| {
                (
                    e.label.as_ref(),
                    e.shown_time(),
                    e.recent.as_ref().map(|r| r.folder.as_ref()),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [("new.txt", 200, Some("~")), ("old.txt", 100, Some("~"))]
        );
        assert_eq!(
            entries[0].name.as_bytes(),
            dir.join("new.txt").as_os_str().as_bytes()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
