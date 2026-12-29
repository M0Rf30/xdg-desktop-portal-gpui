//! Paths as text: the `file://` URIs the portal returns, paths typed into the dialog, names
//! for files that must not collide, and the completions offered while typing.

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};

/// What stays as it is in a URI path, exactly as GLib's `g_filename_to_uri` leaves it, so
/// that thumbnails and recent files are found under the same URI: the unreserved characters,
/// `/`, `:`, `@` and the sub-delimiters except `;`.
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');

/// The `file://` URI of an absolute path. Paths are bytes on Linux, so a name that is not
/// UTF-8 is encoded byte for byte.
pub fn uri(path: &Path) -> String {
    format!(
        "file://{}",
        percent_encode(path.as_os_str().as_bytes(), PATH)
    )
}

/// A path the way the frontend sends it: a byte string with a terminating NUL. `None` when
/// it is empty or not absolute.
pub fn from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    let path = PathBuf::from(OsStr::from_bytes(bytes));
    path.is_absolute().then_some(path)
}

/// A path typed by the user: `~` and `~/…` start at `home`, a relative one at `base`.
/// `.` and `..` are resolved by name, without touching the disk.
pub fn resolve(base: &Path, text: &str, home: &Path) -> PathBuf {
    let text = text.trim();
    let joined = if text == "~" {
        home.to_path_buf()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home.join(rest)
    } else if text.starts_with('/') {
        PathBuf::from(text)
    } else {
        base.join(text)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// A file name from the frontend reduced to one safe component: directories are dropped,
/// and a name that is nothing (empty, `.`, `..`) becomes `fallback`. The bytes are kept as
/// they are: a name need not be UTF-8.
pub fn file_name(raw: &[u8], fallback: &str) -> OsString {
    let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
    let last = raw
        .rsplit(|&byte| byte == b'/')
        .find(|part| !part.is_empty())
        .unwrap_or_default();
    if matches!(last, b"" | b"." | b"..") {
        fallback.into()
    } else {
        OsStr::from_bytes(last).to_owned()
    }
}

/// Splits a name into the part kept in front of a counter and the extension: `a.txt` into
/// `a` and `.txt`, `a.tar.gz` into `a` and `.tar.gz`, `.bashrc` and `README` whole.
fn split_extension(name: &[u8]) -> (&[u8], &[u8]) {
    let dot = name.iter().rposition(|&byte| byte == b'.');
    let Some(dot) = dot.filter(|&i| i > 0) else {
        return (name, b"");
    };
    let dot = match name[..dot].strip_suffix(b".tar") {
        Some(stem) if !stem.is_empty() => stem.len(),
        _ => dot,
    };
    name.split_at(dot)
}

/// The name for a file when `taken` says which ones are in the way: the name itself if it is
/// free, else `name (1).ext`, `name (2).ext`, …
pub fn unique_name(name: &OsStr, taken: impl Fn(&OsStr) -> bool) -> OsString {
    if !taken(name) {
        return name.to_owned();
    }
    let (stem, extension) = split_extension(name.as_bytes());
    (1..)
        .map(|n| OsString::from_vec([stem, format!(" ({n})").as_bytes(), extension].concat()))
        .find(|candidate| !taken(candidate))
        .expect("a counter that never ends")
}

/// Names for `wanted` in one folder, in order. A name is changed when an earlier name of the
/// list got it, or when a file of that name exists (`exists`) and `avoid_existing`. A name
/// with a counter never takes an existing file: nobody was asked about replacing that one.
pub fn assign_names(
    wanted: &[OsString],
    avoid_existing: bool,
    exists: impl Fn(&OsStr) -> bool,
) -> Vec<OsString> {
    let mut used: HashSet<OsString> = HashSet::new();
    wanted
        .iter()
        .map(|name| {
            let name = unique_name(name, |candidate| {
                used.contains(candidate)
                    || ((avoid_existing || candidate != name.as_os_str()) && exists(candidate))
            });
            used.insert(name.clone());
            name
        })
        .collect()
}

/// A way to finish what is being typed in the location field.
#[derive(Clone, Debug, PartialEq)]
pub struct Completion {
    /// The whole text to put in the field.
    pub text: String,
    /// The last component, for the list.
    pub label: String,
    pub is_dir: bool,
}

/// Completions of `typed` (a path, `~/` and relative ones allowed) among the entries of its
/// folder: `names` are `(name, is_dir)` of that folder, as [`completion_folder`] resolved.
/// Hidden entries only show when the typed part starts with a dot. Folders come first.
pub fn complete(typed: &str, names: &[(String, bool)], dirs_only: bool) -> Vec<Completion> {
    let (folder_text, prefix) = split_typed(typed);
    let prefix_lower = prefix.to_lowercase();
    let mut found: Vec<Completion> = names
        .iter()
        .filter(|(name, is_dir)| {
            (*is_dir || !dirs_only)
                && name.to_lowercase().starts_with(&prefix_lower)
                && (prefix.starts_with('.') || !name.starts_with('.'))
        })
        .map(|(name, is_dir)| Completion {
            text: format!("{folder_text}{name}{}", if *is_dir { "/" } else { "" }),
            label: name.clone(),
            is_dir: *is_dir,
        })
        .collect();
    found.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    found
}

/// `("/home/me/Do", …)` → `("/home/me/", "Do")`: the folder part kept as typed, and the part
/// being completed.
fn split_typed(typed: &str) -> (&str, &str) {
    typed.split_at(typed.rfind('/').map_or(0, |i| i + 1))
}

/// The folder whose entries complete `typed`.
pub fn completion_folder(base: &Path, typed: &str, home: &Path) -> PathBuf {
    let (folder_text, _) = split_typed(typed);
    if folder_text.is_empty() {
        base.to_path_buf()
    } else {
        resolve(base, folder_text, home)
    }
}

/// The longest text all of `texts` start with, compared without regard to case and
/// returned as the first one spells it.
pub fn common_prefix(texts: &[&str]) -> String {
    let Some((first, rest)) = texts.split_first() else {
        return String::new();
    };
    let mut end = first.len();
    for other in rest {
        end = first
            .char_indices()
            .zip(other.chars())
            .take_while(|((i, a), b)| *i < end && a.to_lowercase().eq(b.to_lowercase()))
            .last()
            .map_or(0, |((i, c), _)| i + c.len_utf8());
    }
    first[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_are_percent_encoded_byte_for_byte() {
        assert_eq!(
            uri(Path::new("/home/me/a b.txt")),
            "file:///home/me/a%20b.txt"
        );
        assert_eq!(
            uri(Path::new("/tmp/é#?%.txt")),
            "file:///tmp/%C3%A9%23%3F%25.txt"
        );
        assert_eq!(
            uri(Path::new("/a/b-c_d.e~f/(g)+h,i;j=k:l@m")),
            "file:///a/b-c_d.e~f/(g)+h,i%3Bj=k:l@m"
        );
        assert_eq!(uri(Path::new("/")), "file:///");
        let raw = Path::new(OsStr::from_bytes(b"/tmp/\xff\xfe"));
        assert_eq!(uri(raw), "file:///tmp/%FF%FE");
    }

    #[test]
    fn byte_paths_lose_their_nul_and_must_be_absolute() {
        assert_eq!(from_bytes(b"/home/me\0"), Some(PathBuf::from("/home/me")));
        assert_eq!(from_bytes(b"/home/me"), Some(PathBuf::from("/home/me")));
        assert_eq!(from_bytes(b"relative\0"), None);
        assert_eq!(from_bytes(b"\0"), None);
    }

    #[test]
    fn typed_paths_resolve_by_name() {
        let (base, home) = (Path::new("/srv/data"), Path::new("/home/me"));
        assert_eq!(resolve(base, "~", home), Path::new("/home/me"));
        assert_eq!(
            resolve(base, "~/Docs/../Music", home),
            Path::new("/home/me/Music")
        );
        assert_eq!(resolve(base, "/etc/./fstab", home), Path::new("/etc/fstab"));
        assert_eq!(
            resolve(base, "sub/file.txt", home),
            Path::new("/srv/data/sub/file.txt")
        );
        assert_eq!(resolve(base, "../x", home), Path::new("/srv/x"));
        assert_eq!(resolve(base, "/../..", home), Path::new("/"));
        assert_eq!(resolve(base, "  /tmp  ", home), Path::new("/tmp"));
    }

    #[test]
    fn requested_names_lose_directories() {
        let name = |raw: &[u8]| file_name(raw, "file").into_vec();
        assert_eq!(name(b"report.pdf\0"), b"report.pdf");
        assert_eq!(name(b"../../etc/passwd"), b"passwd");
        assert_eq!(name(b"dir/\0"), b"dir");
        assert_eq!(name(b"..\0"), b"file");
        assert_eq!(name(b"\0"), b"file");
        assert_eq!(name(b"d/caf\xe9.jpg\0"), b"caf\xe9.jpg");
    }

    #[test]
    fn counters_go_before_the_extension() {
        let unique = |name: &str, taken: &[&str]| {
            unique_name(OsStr::new(name), |n| {
                taken.iter().any(|t| n == OsStr::new(t))
            })
        };
        assert_eq!(unique("a.txt", &[]), *"a.txt");
        assert_eq!(unique("a.txt", &["a.txt", "a (1).txt"]), *"a (2).txt");
        assert_eq!(unique("x.tar.gz", &["x.tar.gz"]), *"x (1).tar.gz");
        assert_eq!(unique("README", &["README"]), *"README (1)");
        assert_eq!(unique(".bashrc", &[".bashrc"]), *".bashrc (1)");
        assert_eq!(
            unique("my.report.v2.txt", &["my.report.v2.txt"]),
            *"my.report.v2 (1).txt"
        );
        let raw = OsStr::from_bytes(b"caf\xe9.jpg");
        assert_eq!(
            unique_name(raw, |n| n == raw).into_vec(),
            b"caf\xe9 (1).jpg"
        );
    }

    #[test]
    fn saved_files_get_distinct_names_in_order() {
        let wanted = ["a.txt", "b.txt", "a.txt", "a.txt"].map(OsString::from);
        let on_disk = |n: &OsStr| n == OsStr::new("b.txt");
        // Replacing: only the repeats within the request change.
        assert_eq!(
            assign_names(&wanted, false, on_disk),
            ["a.txt", "b.txt", "a (1).txt", "a (2).txt"].map(OsString::from)
        );
        // Keeping both: what is on disk is avoided as well.
        assert_eq!(
            assign_names(&wanted, true, on_disk),
            ["a.txt", "b (1).txt", "a (1).txt", "a (2).txt"].map(OsString::from)
        );
    }

    #[test]
    fn a_counter_never_takes_an_existing_file() {
        let wanted = ["a.txt", "a.txt"].map(OsString::from);
        let on_disk = |n: &OsStr| n == OsStr::new("a (1).txt");
        assert_eq!(
            assign_names(&wanted, false, on_disk),
            ["a.txt", "a (2).txt"].map(OsString::from)
        );
    }

    fn folder() -> Vec<(String, bool)> {
        [
            ("Documents", true),
            ("Downloads", true),
            ("dotfile.txt", false),
            (".config", true),
            ("notes.txt", false),
        ]
        .map(|(n, d)| (n.to_owned(), d))
        .into()
    }

    #[test]
    fn completions_keep_what_was_typed_and_put_folders_first() {
        let found = complete("~/do", &folder(), false);
        let texts: Vec<&str> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["~/Documents/", "~/Downloads/", "~/dotfile.txt"]);
        assert!(found[0].is_dir && !found[2].is_dir);
    }

    #[test]
    fn hidden_entries_complete_only_after_a_dot() {
        assert_eq!(complete("/home/me/", &folder(), false).len(), 4);
        let found = complete("/home/me/.c", &folder(), false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "/home/me/.config/");
    }

    #[test]
    fn folder_pickers_complete_folders_only() {
        let found = complete("do", &folder(), true);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|c| c.is_dir));
    }

    #[test]
    fn the_completed_folder_is_the_typed_one() {
        let (base, home) = (Path::new("/srv"), Path::new("/home/me"));
        assert_eq!(completion_folder(base, "do", home), Path::new("/srv"));
        assert_eq!(completion_folder(base, "~/Do", home), Path::new("/home/me"));
        assert_eq!(completion_folder(base, "/etc/ss", home), Path::new("/etc"));
        assert_eq!(completion_folder(base, "a/b/", home), Path::new("/srv/a/b"));
    }

    #[test]
    fn common_prefixes() {
        assert_eq!(common_prefix(&["Documents/", "Downloads/"]), "Do");
        assert_eq!(common_prefix(&["abc", "ABD"]), "ab");
        assert_eq!(common_prefix(&["only"]), "only");
        assert_eq!(common_prefix(&["é1", "é2"]), "é");
        assert_eq!(common_prefix(&["a", "b"]), "");
        assert_eq!(common_prefix(&[]), "");
    }
}
