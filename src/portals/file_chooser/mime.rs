//! File names and contents to MIME types, from the shared-mime-info database
//! (`$XDG_DATA_DIRS/mime/{globs2,subclasses,aliases}`), for the filters that name a type.
//!
//! The glob lookup follows the shared-mime-info specification in outline: a literal name
//! beats a suffix, the longest suffix beats a shorter one, the heavier rule wins a tie, and
//! rules match without regard to case unless they are marked `cs`. Files whose name tells
//! nothing are sniffed for a handful of well-known signatures, then for text.

use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

use super::filter::glob_match;

pub const DIRECTORY: &str = "inode/directory";
pub const PLAIN_TEXT: &str = "text/plain";
pub const OCTET_STREAM: &str = "application/octet-stream";

/// One line of `globs2`.
struct Rule {
    weight: u32,
    mime: String,
    /// The glob as written, folded to lower case unless the rule is case-sensitive.
    pattern: String,
    case_sensitive: bool,
}

#[derive(Default)]
pub struct MimeDb {
    /// Whole file names (`Makefile`), by folded name.
    literals: HashMap<String, Vec<Rule>>,
    /// `*.ext` rules, by folded text after `*.` (`tar.gz`).
    suffixes: HashMap<String, Vec<Rule>>,
    /// Everything else.
    patterns: Vec<Rule>,
    parents: HashMap<String, Vec<String>>,
    aliases: HashMap<String, String>,
}

/// The database of this machine, read once.
pub fn database() -> Arc<MimeDb> {
    static DB: LazyLock<Arc<MimeDb>> = LazyLock::new(|| {
        let read = |name: &str| -> String {
            data_dirs()
                .iter()
                .filter_map(|dir| std::fs::read_to_string(dir.join("mime").join(name)).ok())
                .collect::<Vec<_>>()
                .join("\n")
        };
        Arc::new(MimeDb::parse(
            &read("globs2"),
            &read("subclasses"),
            &read("aliases"),
        ))
    });
    DB.clone()
}

/// `$XDG_DATA_HOME` then `$XDG_DATA_DIRS`, the order the database layers in.
fn data_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
        });
    let system = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(
            system
                .split(':')
                .filter(|d| !d.is_empty())
                .map(PathBuf::from),
        )
        .collect()
}

impl MimeDb {
    pub fn parse(globs2: &str, subclasses: &str, aliases: &str) -> Self {
        let mut db = MimeDb::default();
        for line in globs2.lines().filter(|l| !l.starts_with('#')) {
            let mut parts = line.splitn(4, ':');
            let (Some(weight), Some(mime), Some(glob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if glob == "__NOGLOBS__" || glob.is_empty() {
                continue;
            }
            let case_sensitive = parts
                .next()
                .is_some_and(|f| f.split(',').any(|f| f == "cs"));
            let rule = |pattern: &str| Rule {
                weight: weight.parse().unwrap_or(50),
                mime: mime.to_owned(),
                pattern: fold(pattern, case_sensitive),
                case_sensitive,
            };
            if !glob.contains(['*', '?', '[', '\\']) {
                db.literals
                    .entry(fold(glob, false))
                    .or_default()
                    .push(rule(glob));
            } else if let Some(ext) = glob.strip_prefix("*.")
                && !ext.contains(['*', '?', '[', '\\'])
            {
                db.suffixes
                    .entry(fold(ext, false))
                    .or_default()
                    .push(rule(ext));
            } else {
                db.patterns.push(rule(glob));
            }
        }
        for line in subclasses.lines().filter(|l| !l.starts_with('#')) {
            if let Some((child, parent)) = line.split_once(' ') {
                db.parents
                    .entry(child.trim().to_owned())
                    .or_default()
                    .push(parent.trim().to_owned());
            }
        }
        for line in aliases.lines().filter(|l| !l.starts_with('#')) {
            if let Some((alias, canonical)) = line.split_once(' ') {
                db.aliases
                    .insert(alias.trim().to_owned(), canonical.trim().to_owned());
            }
        }
        db
    }

    /// The type the name of a file says it has.
    pub fn guess(&self, name: &str) -> Option<&str> {
        let folded = fold(name, false);
        fn best<'a>(rules: &'a [Rule], text: &str) -> Option<&'a str> {
            rules
                .iter()
                .filter(|r| {
                    if r.case_sensitive {
                        r.pattern == text
                    } else {
                        true
                    }
                })
                .fold(None::<&Rule>, |best, r| match best {
                    Some(b) if b.weight >= r.weight => Some(b),
                    _ => Some(r),
                })
                .map(|r| r.mime.as_str())
        }
        if let Some(rules) = self.literals.get(&folded)
            && let Some(mime) = best(rules, name)
        {
            return Some(mime);
        }
        // Every suffix after a dot, longest first: `a.tar.gz` tries `tar.gz`, then `gz`.
        for (at, _) in name.match_indices('.') {
            let suffix = &name[at + 1..];
            if let Some(rules) = self.suffixes.get(&fold(suffix, false))
                && let Some(mime) = best(rules, suffix)
            {
                return Some(mime);
            }
        }
        self.patterns
            .iter()
            .filter(|r| glob_match(&r.pattern, if r.case_sensitive { name } else { &folded }))
            .fold(None::<&Rule>, |best, r| match best {
                Some(b) if (b.weight, b.pattern.len()) >= (r.weight, r.pattern.len()) => Some(b),
                _ => Some(r),
            })
            .map(|r| r.mime.as_str())
    }

    fn canonical<'a>(&'a self, mime: &'a str) -> &'a str {
        self.aliases.get(mime).map_or(mime, String::as_str)
    }

    /// `mime` and every type it is a kind of, including the ones the database leaves
    /// implicit: any `text/*` is plain text, and any file is a binary stream.
    pub fn ancestors(&self, mime: &str) -> Vec<String> {
        let mime = self.canonical(mime);
        let mut seen = HashSet::new();
        let mut order = Vec::new();
        let mut queue = vec![mime.to_owned()];
        while let Some(next) = queue.pop() {
            if !seen.insert(next.clone()) {
                continue;
            }
            for parent in self.parents.get(&next).into_iter().flatten() {
                queue.push(self.canonical(parent).to_owned());
            }
            order.push(next);
        }
        if mime.starts_with("text/") && seen.insert(PLAIN_TEXT.to_owned()) {
            order.push(PLAIN_TEXT.to_owned());
        }
        if !mime.starts_with("inode/") && seen.insert(OCTET_STREAM.to_owned()) {
            order.push(OCTET_STREAM.to_owned());
        }
        order
    }

    /// Whether `mime` is `pattern`, a kind of it, or (for `type/*`) any type of that group.
    pub fn is_a(&self, mime: &str, pattern: &str) -> bool {
        let ancestors = self.ancestors(mime);
        match pattern.strip_suffix("/*") {
            Some(group) => ancestors
                .iter()
                .any(|a| a.split_once('/').is_some_and(|(g, _)| g == group)),
            None => {
                let pattern = self.canonical(pattern);
                ancestors.iter().any(|a| a == pattern)
            }
        }
    }
}

/// The key a name is stored under: lower case, unless the rule cares about case.
fn fold(text: &str, case_sensitive: bool) -> String {
    if case_sensitive {
        text.to_owned()
    } else {
        text.to_lowercase()
    }
}

/// The type of `path`, named `name`: what the name says, else what the first bytes say.
pub fn detect(db: &MimeDb, path: &Path, name: &str, sniff_content: bool) -> String {
    if let Some(mime) = db.guess(name) {
        return mime.to_owned();
    }
    if sniff_content {
        sniff(path).to_owned()
    } else {
        OCTET_STREAM.to_owned()
    }
}

/// Signatures of formats that are often saved without an extension.
const MAGIC: &[(&[u8], &str)] = &[
    (b"\x89PNG\r\n\x1a\n", "image/png"),
    (b"\xff\xd8\xff", "image/jpeg"),
    (b"GIF87a", "image/gif"),
    (b"GIF89a", "image/gif"),
    (b"%PDF-", "application/pdf"),
    (b"PK\x03\x04", "application/zip"),
    (b"\x1f\x8b", "application/gzip"),
    (b"\x7fELF", "application/x-executable"),
];

/// The type of a file from its first bytes: a known signature, else text when it reads as
/// UTF-8 without control characters, else a binary stream.
fn sniff(path: &Path) -> &'static str {
    let mut head = [0u8; 512];
    let read = std::fs::File::open(path).and_then(|mut f| f.read(&mut head));
    match read {
        Ok(n) => sniff_bytes(&head[..n]),
        Err(_) => OCTET_STREAM,
    }
}

fn sniff_bytes(head: &[u8]) -> &'static str {
    if let Some((_, mime)) = MAGIC.iter().find(|(magic, _)| head.starts_with(magic)) {
        return mime;
    }
    // A 512-byte window can end inside a multi-byte character.
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        Err(e) if e.error_len().is_none() => {
            std::str::from_utf8(&head[..e.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return OCTET_STREAM,
    };
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0c'))
    {
        OCTET_STREAM
    } else {
        PLAIN_TEXT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> MimeDb {
        MimeDb::parse(
            "# comment\n\
             50:text/plain:*.txt\n\
             50:application/gzip:*.gz\n\
             50:application/x-compressed-tar:*.tar.gz\n\
             50:text/x-makefile:Makefile\n\
             50:image/png:*.png\n\
             50:text/x-genie:*.gs:cs\n\
             10:text/x-readme:README*\n\
             80:text/x-readme-better:README*\n\
             50:application/x-core:core:cs\n\
             50:application/x-removed:*.zzz\n\
             50:application/x-removed:__NOGLOBS__\n",
            "text/x-makefile text/plain\n\
             image/svg+xml application/xml\n\
             application/xml text/plain\n\
             application/x-compressed-tar application/gzip\n",
            "image/x-png image/png\n",
        )
    }

    #[test]
    fn names_resolve_longest_suffix_first_and_ignore_case() {
        let db = db();
        assert_eq!(db.guess("notes.TXT"), Some("text/plain"));
        assert_eq!(db.guess("a.tar.gz"), Some("application/x-compressed-tar"));
        assert_eq!(db.guess("a.gz"), Some("application/gzip"));
        assert_eq!(db.guess("makefile"), Some("text/x-makefile"));
        assert_eq!(db.guess("unknown.bin"), None);
    }

    #[test]
    fn case_sensitive_rules_and_heavier_patterns() {
        let db = db();
        assert_eq!(db.guess("x.gs"), Some("text/x-genie"));
        assert_eq!(db.guess("x.GS"), None);
        assert_eq!(db.guess("core"), Some("application/x-core"));
        assert_eq!(db.guess("Core"), None);
        assert_eq!(db.guess("README.md"), Some("text/x-readme-better"));
    }

    #[test]
    fn types_are_kinds_of_their_parents_and_aliases_count() {
        let db = db();
        assert!(db.is_a("application/x-compressed-tar", "application/gzip"));
        assert!(db.is_a("image/svg+xml", "text/plain"));
        assert!(db.is_a("image/x-png", "image/png"));
        assert!(db.is_a("image/png", "image/x-png"));
        assert!(!db.is_a("image/png", "text/plain"));
    }

    #[test]
    fn wildcard_subtypes_match_the_whole_group() {
        let db = db();
        assert!(db.is_a("image/png", "image/*"));
        assert!(db.is_a("image/svg+xml", "image/*"));
        assert!(!db.is_a("text/plain", "image/*"));
        // A kind of text counts as text through its parents.
        assert!(db.is_a("image/svg+xml", "text/*"));
    }

    #[test]
    fn implicit_ancestors() {
        let db = db();
        assert!(db.is_a("text/x-unlisted", "text/plain"));
        assert!(db.is_a("image/png", OCTET_STREAM));
        assert!(!db.is_a(DIRECTORY, OCTET_STREAM));
    }

    #[test]
    fn content_sniffing() {
        assert_eq!(sniff_bytes(b"\x89PNG\r\n\x1a\n...."), "image/png");
        assert_eq!(sniff_bytes(b"%PDF-1.7"), "application/pdf");
        assert_eq!(sniff_bytes("héllo\nwörld\t!".as_bytes()), PLAIN_TEXT);
        assert_eq!(sniff_bytes(b""), PLAIN_TEXT);
        assert_eq!(sniff_bytes(b"abc\0def"), OCTET_STREAM);
        assert_eq!(sniff_bytes(&[0xff, 0xfe, 0x00, 0x80]), OCTET_STREAM);
        // A multi-byte character cut by the end of the window is still text.
        assert_eq!(sniff_bytes(&"é".as_bytes()[..1]), PLAIN_TEXT);
    }
}
