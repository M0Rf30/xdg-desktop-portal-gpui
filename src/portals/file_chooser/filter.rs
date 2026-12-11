//! File filters as the portal sends them: a name and a list of glob or MIME patterns.

use super::mime::MimeDb;

/// `(kind, pattern)` on the wire: kind 0 is a glob, 1 a MIME type.
pub type WirePattern = (u32, String);
/// `(name, patterns)` on the wire.
pub type WireFilter = (String, Vec<WirePattern>);

#[derive(Clone, Debug, PartialEq)]
pub enum Pattern {
    /// `*.png`, matched against the file name without regard to case.
    Glob(String),
    /// `image/png`, or `image/*` for every image type. A type matches the files that are
    /// that type or a kind of it.
    Mime(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filter {
    pub name: String,
    pub patterns: Vec<Pattern>,
    /// As received, returned as the chosen filter.
    wire: WireFilter,
}

impl Filter {
    pub fn from_wire(wire: WireFilter) -> Self {
        let patterns = wire
            .1
            .iter()
            .filter_map(|(kind, pattern)| match kind {
                0 => Some(Pattern::Glob(pattern.clone())),
                1 => Some(Pattern::Mime(pattern.clone())),
                _ => None,
            })
            .collect();
        Self {
            name: wire.0.clone(),
            patterns,
            wire,
        }
    }

    pub fn to_wire(&self) -> WireFilter {
        self.wire.clone()
    }

    /// Whether the filter needs the type of a file, not only its name.
    pub fn wants_mime(&self) -> bool {
        self.patterns.iter().any(|p| matches!(p, Pattern::Mime(_)))
    }

    /// Whether a file called `name` of type `mime` passes.
    pub fn matches(&self, db: &MimeDb, name: &str, mime: &str) -> bool {
        self.patterns.iter().any(|pattern| match pattern {
            Pattern::Glob(glob) => glob_match(&glob.to_lowercase(), &name.to_lowercase()),
            Pattern::Mime(wanted) => db.is_a(mime, wanted),
        })
    }
}

/// Shell-style matching of the whole of `text`: `*` any run, `?` any one character,
/// `[abc]` / `[a-z]` / `[!abc]` a set, `\` takes the next character literally.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    // Where the last `*` was, and how much of the text it has swallowed so far.
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p += 1;
                continue;
            }
            Some('?') => {
                p += 1;
                t += 1;
                continue;
            }
            Some('[') => {
                if let Some((hit, next)) = class(&pattern, p, text[t]) {
                    if hit {
                        p = next;
                        t += 1;
                        continue;
                    }
                } else if text[t] == '[' {
                    // No closing bracket: a literal one.
                    p += 1;
                    t += 1;
                    continue;
                }
            }
            Some('\\') if pattern.get(p + 1) == Some(&text[t]) => {
                p += 2;
                t += 1;
                continue;
            }
            Some(&c) if c != '\\' && c == text[t] => {
                p += 1;
                t += 1;
                continue;
            }
            _ => {}
        }
        // Mismatch: let the last `*` take one more character.
        match star {
            Some((sp, st)) => {
                star = Some((sp, st + 1));
                p = sp + 1;
                t = st + 1;
            }
            None => return false,
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// Whether the set starting at `pattern[open]` (a `[`) holds `c`, and where the pattern
/// continues after it. `None` when the set is never closed.
fn class(pattern: &[char], open: usize, c: char) -> Option<(bool, usize)> {
    let mut i = open + 1;
    let negated = matches!(pattern.get(i), Some('!' | '^'));
    if negated {
        i += 1;
    }
    let first = i;
    let mut hit = false;
    loop {
        let &lo = pattern.get(i)?;
        // A `]` right after the opening is a member, not the end.
        if lo == ']' && i > first {
            return Some((hit != negated, i + 1));
        }
        if pattern.get(i + 1) == Some(&'-') && pattern.get(i + 2).is_some_and(|&hi| hi != ']') {
            hit |= (lo..=pattern[i + 2]).contains(&c);
            i += 3;
        } else {
            hit |= lo == c;
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("*.png", "a.png"));
        assert!(glob_match("*.png", ".png"));
        assert!(!glob_match("*.png", "a.png.bak"));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(glob_match("a*b*c", "abc"));
        assert!(!glob_match("a*b*c", "acb"));
        assert!(glob_match("?at", "cat"));
        assert!(!glob_match("?at", "at"));
        assert!(glob_match("*", ""));
        assert!(glob_match("img_[0-9][0-9].jpg", "img_42.jpg"));
        assert!(!glob_match("img_[0-9][0-9].jpg", "img_4x.jpg"));
        assert!(glob_match("[!a]*", "bcd"));
        assert!(!glob_match("[!a]*", "abc"));
        assert!(glob_match("[]x]", "]"));
        assert!(glob_match("a\\*b", "a*b"));
        assert!(!glob_match("a\\*b", "aXb"));
        assert!(glob_match("[abc", "[abc"));
        assert!(glob_match("*.tar.*", "x.tar.gz"));
        assert!(glob_match("é*", "été"));
    }

    fn filter(patterns: &[(u32, &str)]) -> Filter {
        Filter::from_wire((
            "f".into(),
            patterns.iter().map(|(k, p)| (*k, p.to_string())).collect(),
        ))
    }

    fn db() -> MimeDb {
        MimeDb::parse("", "image/svg+xml application/xml\n", "")
    }

    #[test]
    fn glob_patterns_ignore_case() {
        let f = filter(&[(0, "*.PNG"), (0, "*.jpg")]);
        let db = db();
        assert!(f.matches(&db, "a.png", "image/png"));
        assert!(f.matches(&db, "A.JPG", "image/jpeg"));
        assert!(!f.matches(&db, "a.gif", "image/gif"));
    }

    #[test]
    fn mime_patterns_use_the_type_and_its_wildcards() {
        let db = db();
        let images = filter(&[(1, "image/*")]);
        assert!(images.matches(&db, "x", "image/webp"));
        assert!(!images.matches(&db, "x", "audio/ogg"));
        let xml = filter(&[(1, "application/xml")]);
        assert!(xml.matches(&db, "x", "image/svg+xml"));
        assert!(!xml.matches(&db, "x", "image/png"));
    }

    #[test]
    fn any_pattern_of_the_filter_is_enough() {
        let f = filter(&[(0, "*.txt"), (1, "image/png")]);
        let db = db();
        assert!(f.matches(&db, "notes.txt", "application/octet-stream"));
        assert!(f.matches(&db, "x", "image/png"));
        assert!(!f.matches(&db, "x", "image/gif"));
        assert!(f.wants_mime());
        assert!(!filter(&[(0, "*")]).wants_mime());
    }

    #[test]
    fn the_wire_form_comes_back_unchanged() {
        let wire = (
            "Images".to_string(),
            vec![(0, "*.png".to_string()), (1, "image/png".to_string())],
        );
        assert_eq!(Filter::from_wire(wire.clone()).to_wire(), wire);
    }
}
