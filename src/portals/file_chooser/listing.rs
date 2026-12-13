//! Reading a folder for the file list: entries with their size, time and type, read on a
//! thread of their own and handed over in batches so a huge folder fills in as it is read.
//! Also the sort order and the text shown for sizes and times.

use std::{
    cmp::Ordering,
    collections::HashSet,
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::channel::mpsc;
use gpui::SharedString;

use super::mime::{self, MimeDb};

/// One file or folder of the listed folder.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: OsString,
    /// `name` as text; invalid UTF-8 is replaced.
    pub label: SharedString,
    pub is_dir: bool,
    pub hidden: bool,
    pub size: u64,
    /// Seconds since the epoch.
    pub modified: i64,
    pub mime: String,
    /// Set for what the Recent place lists, files from many folders: `name` is then the full
    /// path.
    pub recent: Option<Recent>,
}

/// What the Recent place knows of a file besides what the disk says.
#[derive(Clone, Debug)]
pub struct Recent {
    /// The folder the file is in, as text for a person (`~/Documents`).
    pub folder: SharedString,
    /// When it was last used, seconds since the epoch.
    pub used: i64,
}

impl Entry {
    /// The time the list shows and sorts by: when a recent file was used, else when the file
    /// was modified.
    pub fn shown_time(&self) -> i64 {
        self.recent.as_ref().map_or(self.modified, |r| r.used)
    }
}

/// What the reading thread sends.
pub enum Chunk {
    Entries(Vec<Entry>),
    /// Everything has been sent.
    Done,
    /// The folder cannot be read.
    Failed(String),
}

/// How many entries go in a batch.
const BATCH: usize = 500;

/// What to read.
#[derive(Clone, Copy)]
pub struct Want {
    /// Leave files out.
    pub dirs_only: bool,
    /// Look into files whose names do not tell their type: only filters by type need it.
    pub sniff_content: bool,
}

/// Reads `dir` into `tx`, blocking until it is all sent; run it on a background executor.
/// A dropped receiver stops it at the next batch.
pub fn read(dir: PathBuf, want: Want, db: Arc<MimeDb>, tx: mpsc::UnboundedSender<Chunk>) {
    let reader = match std::fs::read_dir(&dir) {
        Ok(reader) => reader,
        Err(e) => {
            let _ = tx.unbounded_send(Chunk::Failed(describe(&e)));
            return;
        }
    };
    // Names the folder asks to hide, one per line, as GLib honours.
    let hidden = read_hidden(&dir);
    let mut batch = Vec::with_capacity(BATCH);
    for item in reader.flatten() {
        if tx.is_closed() {
            return;
        }
        if let Some(entry) = entry(&item, &hidden, want, &db) {
            batch.push(entry);
        }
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

/// The names `dir/.hidden` lists. Only a regular file of sane size counts: a FIFO there would
/// block the reader forever.
fn read_hidden(dir: &Path) -> HashSet<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    const LIMIT: u64 = 1 << 20;
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(dir.join(".hidden"))
    else {
        return HashSet::new();
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return HashSet::new();
    }
    let mut bytes = Vec::new();
    if file.take(LIMIT).read_to_end(&mut bytes).is_err() {
        return HashSet::new();
    }
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A readable reason for a failed read, without the OS error number.
pub fn describe(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.split_once(" (os error") {
        Some((reason, _)) => reason.to_owned(),
        None => text,
    }
}

fn entry(
    item: &std::fs::DirEntry,
    hidden: &HashSet<String>,
    want: Want,
    db: &MimeDb,
) -> Option<Entry> {
    let name = item.file_name();
    let path = item.path();
    // Follow links, but keep a dangling one as the file it is.
    let meta = std::fs::metadata(&path)
        .or_else(|_| std::fs::symlink_metadata(&path))
        .ok()?;
    let is_dir = meta.is_dir();
    if want.dirs_only && !is_dir {
        return None;
    }
    let label = name.to_string_lossy();
    let mime = if is_dir {
        mime::DIRECTORY.to_owned()
    } else {
        mime::detect(db, &path, &label, want.sniff_content && meta.is_file())
    };
    Some(Entry {
        hidden: label.starts_with('.') || hidden.contains(label.as_ref()),
        label: label.as_ref().to_owned().into(),
        name,
        is_dir,
        size: if is_dir { 0 } else { meta.len() },
        modified: meta.mtime(),
        mime,
        recent: None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Modified,
}

/// The order of the list: folders before files whatever the key, then by `key`, names
/// breaking ties. `ascending` flips the key and the tie-break but not the folders.
pub fn compare(a: &Entry, b: &Entry, key: SortKey, ascending: bool) -> Ordering {
    let by_key = match key {
        SortKey::Name => natural_cmp(&a.label, &b.label),
        SortKey::Size => a.size.cmp(&b.size),
        SortKey::Modified => a.shown_time().cmp(&b.shown_time()),
    };
    let ordered = by_key.then_with(|| natural_cmp(&a.label, &b.label));
    b.is_dir.cmp(&a.is_dir).then(if ascending {
        ordered
    } else {
        ordered.reverse()
    })
}

/// Case-insensitive comparison in which runs of digits compare as numbers: `a2` before `a10`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let (x, y) = (digits(&mut a), digits(&mut b));
                // Same value: fewer leading zeros first.
                let (tx, ty) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
                let order = tx
                    .len()
                    .cmp(&ty.len())
                    .then_with(|| tx.cmp(ty))
                    .then_with(|| x.len().cmp(&y.len()));
                if order != Ordering::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                let order = x.to_lowercase().cmp(y.to_lowercase());
                if order != Ordering::Equal {
                    return order;
                }
                a.next();
                b.next();
            }
        }
    }
}

fn digits(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut run = String::new();
    while let Some(c) = chars.next_if(char::is_ascii_digit) {
        run.push(c);
    }
    run
}

/// `1.5 MB` with decimal units, as file managers show; `1,5 MB` in Italian.
pub fn format_size(bytes: u64) -> String {
    format_size_in(bytes, &rust_i18n::locale())
}

fn format_size_in(bytes: u64, locale: &str) -> String {
    const UNITS: [&str; 5] = ["kB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if value < 10.0 {
        let point = rust_i18n::t!("file_chooser.decimal_point", locale = locale);
        format!("{value:.1} {}", UNITS[unit]).replacen('.', &point, 1)
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// `2026-12-11 14:03` (`11/12/2026 14:03` in Italian) in the local time zone.
pub fn format_modified(seconds: i64) -> String {
    // SAFETY: localtime_r only writes the `tm` it is given and reads the time it is handed.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let time: libc::time_t = seconds;
        if libc::localtime_r(&time, &mut tm).is_null() {
            return String::new();
        }
        tm
    };
    format_fields(
        [
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
        ],
        &rust_i18n::locale(),
    )
}

/// Year, month, day, hour and minute in the order and with the separators of `locale`.
fn format_fields([year, month, day, hour, minute]: [i32; 5], locale: &str) -> String {
    rust_i18n::t!(
        "file_chooser.modified_format",
        locale = locale,
        year = format!("{year:04}"),
        month = format!("{month:02}"),
        day = format!("{day:02}"),
        hour = format!("{hour:02}"),
        minute = format!("{minute:02}")
    )
    .into_owned()
}

/// Whether `dir` can be written to by this process.
pub fn is_writable(dir: &Path) -> bool {
    nix::unistd::access(dir, nix::unistd::AccessFlags::W_OK).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool, size: u64, modified: i64) -> Entry {
        Entry {
            name: name.into(),
            label: name.to_owned().into(),
            is_dir,
            hidden: name.starts_with('.'),
            size,
            modified,
            mime: String::new(),
            recent: None,
        }
    }

    fn sorted(entries: &[Entry], key: SortKey, ascending: bool) -> Vec<&str> {
        let mut list: Vec<&Entry> = entries.iter().collect();
        list.sort_by(|a, b| compare(a, b, key, ascending));
        list.iter().map(|e| e.label.as_ref()).collect()
    }

    #[test]
    fn numbers_inside_names_compare_as_numbers() {
        let mut names = ["img10.png", "Img2.png", "img1.png", "img02.png", "b", "A"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            ["A", "b", "img1.png", "Img2.png", "img02.png", "img10.png"]
        );
    }

    #[test]
    fn folders_stay_first_in_either_direction() {
        let entries = [
            entry("b.txt", false, 5, 30),
            entry("zdir", true, 0, 10),
            entry("a.txt", false, 50, 20),
            entry("adir", true, 0, 40),
        ];
        assert_eq!(
            sorted(&entries, SortKey::Name, true),
            ["adir", "zdir", "a.txt", "b.txt"]
        );
        assert_eq!(
            sorted(&entries, SortKey::Name, false),
            ["zdir", "adir", "b.txt", "a.txt"]
        );
        assert_eq!(
            sorted(&entries, SortKey::Size, false),
            ["zdir", "adir", "a.txt", "b.txt"]
        );
        assert_eq!(
            sorted(&entries, SortKey::Modified, true),
            ["zdir", "adir", "a.txt", "b.txt"]
        );
        assert_eq!(
            sorted(&entries, SortKey::Modified, false),
            ["adir", "zdir", "b.txt", "a.txt"]
        );
    }

    #[test]
    fn sizes_use_decimal_units() {
        assert_eq!(format_size_in(0, "en"), "0 B");
        assert_eq!(format_size_in(999, "en"), "999 B");
        assert_eq!(format_size_in(1000, "en"), "1.0 kB");
        assert_eq!(format_size_in(1_536_000, "en"), "1.5 MB");
        assert_eq!(format_size_in(1_536_000, "it"), "1,5 MB");
        assert_eq!(format_size_in(25_000_000_000, "it"), "25 GB");
        assert_eq!(format_size_in(u64::MAX, "en"), "18447 PB");
    }

    #[test]
    fn times_are_zero_padded_in_the_language_order() {
        assert_eq!(format_fields([2026, 3, 4, 5, 6], "en"), "2026-03-04 05:06");
        assert_eq!(format_fields([2026, 3, 4, 5, 6], "it"), "04/03/2026 05:06");
    }

    #[test]
    fn reading_a_folder_hides_by_dot_and_by_hidden_file() {
        let dir = std::env::temp_dir().join(format!("xdpg-listing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        std::fs::write(dir.join(".dot"), "").unwrap();
        std::fs::write(dir.join("secret"), "").unwrap();
        std::fs::write(dir.join(".hidden"), "secret\n").unwrap();
        let db = Arc::new(MimeDb::parse("50:text/plain:*.txt\n", "", ""));
        let want = Want {
            dirs_only: false,
            sniff_content: true,
        };
        let (tx, mut rx) = mpsc::unbounded();
        read(dir.clone(), want, db.clone(), tx);
        let mut entries = Vec::new();
        while let Some(chunk) = futures::executor::block_on(futures::StreamExt::next(&mut rx)) {
            match chunk {
                Chunk::Entries(batch) => entries.extend(batch),
                Chunk::Done => break,
                Chunk::Failed(e) => panic!("{e}"),
            }
        }
        entries.sort_by(|a, b| a.label.cmp(&b.label));
        let seen: Vec<(&str, bool, bool)> = entries
            .iter()
            .map(|e| (e.label.as_ref(), e.is_dir, e.hidden))
            .collect();
        assert_eq!(
            seen,
            [
                (".dot", false, true),
                (".hidden", false, true),
                ("a.txt", false, false),
                ("secret", false, true),
                ("sub", true, false),
            ]
        );
        let a = entries.iter().find(|e| e.label == "a.txt").unwrap();
        assert_eq!((a.size, a.mime.as_str()), (5, "text/plain"));
        // Without a name that says it, the content does.
        let secret = entries.iter().find(|e| e.label == "secret").unwrap();
        assert_eq!(secret.mime, "text/plain");

        let folders = Want {
            dirs_only: true,
            sniff_content: false,
        };
        let (tx, mut rx) = mpsc::unbounded();
        read(dir.clone(), folders, db, tx);
        let mut only = Vec::new();
        while let Some(Chunk::Entries(batch)) =
            futures::executor::block_on(futures::StreamExt::next(&mut rx))
        {
            only.extend(batch);
        }
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].label, "sub");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_folders_report_why() {
        let db = Arc::new(MimeDb::default());
        let want = Want {
            dirs_only: false,
            sniff_content: false,
        };
        let (tx, mut rx) = mpsc::unbounded();
        read(PathBuf::from("/nonexistent-xdpg"), want, db, tx);
        match futures::executor::block_on(futures::StreamExt::next(&mut rx)) {
            Some(Chunk::Failed(reason)) => assert_eq!(reason, "No such file or directory"),
            _ => panic!("expected a failure"),
        }
    }
}
