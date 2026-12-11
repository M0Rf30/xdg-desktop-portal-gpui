//! The niri side of the files: the KDL this backend writes, and a reader for the one thing it
//! needs from the user's config, the `include` lines.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use super::{Bind, Mode};

/// A KDL string literal for `text`. Application ids and shortcut ids come from sandboxed
/// apps, so everything that could end the string or the line is escaped.
pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            // Controls, and the separators KDL counts as line ends (NEL, LS, PS).
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The file niri includes: one `spawn` bind per shortcut that runs `exe` with the activation
/// arguments. `mode` decides whether the key release is told too.
pub fn render(binds: &[Bind], exe: &Path, mode: Mode) -> String {
    let mut out = String::from(
        "// Written by xdg-desktop-portal-gpui for the global shortcuts that applications\n\
         // have bound. Do not edit: it is rewritten whenever they change.\n",
    );
    if binds.is_empty() {
        return out;
    }
    let exe = quote(&exe.to_string_lossy());
    out.push_str("binds {\n");
    for bind in binds {
        let (app, id) = (quote(&bind.app_id), quote(&bind.shortcut_id));
        let key = bind.trigger.niri();
        match mode {
            Mode::Tap => out.push_str(&format!(
                "    {key} repeat=false {{ spawn {exe} \"--activate\" {app} {id}; }}\n"
            )),
            Mode::PressRelease => out.push_str(&format!(
                "    {key} {{ press {{ spawn {exe} \"--activate\" {app} {id}; }} \
                 release {{ spawn {exe} \"--deactivate\" {app} {id}; }} }}\n"
            )),
        }
    }
    out.push_str("}\n");
    out
}

/// The line the user adds to their niri config to load `file`. A file under `home` is
/// written `~/…`, which niri expands, so the line stays short enough to read in the dialog.
pub fn include_line(file: &Path, home: Option<&Path>) -> String {
    let path = match home.and_then(|home| file.strip_prefix(home).ok()) {
        Some(rest) => format!("~/{}", rest.to_string_lossy()),
        None => file.to_string_lossy().into_owned(),
    };
    format!("include optional=true {}", quote(&path))
}

// Reading niri's config

/// One `include` of a config file.
#[derive(Debug, PartialEq)]
struct Include {
    path: String,
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Str(String),
    Equals,
    Open,
    Close,
    /// A newline or `;`.
    End,
    /// `/-`, which disables the node, argument or block after it.
    SlashDash,
}

/// Splits KDL into the tokens the include scanner needs, dropping comments and whitespace.
fn tokens(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            '\n' | '\r' | ';' => {
                out.push(Token::End);
                i += 1;
            }
            c if c.is_whitespace() => i += 1,
            // A line continuation joins the next line to this node.
            '\\' => {
                i += 1;
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                i += 1;
            }
            '/' if next == Some('/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if next == Some('*') => {
                let mut depth = 0;
                while i < chars.len() {
                    match (chars[i], chars.get(i + 1)) {
                        ('/', Some('*')) => {
                            depth += 1;
                            i += 2;
                        }
                        ('*', Some('/')) => {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
            }
            '/' if next == Some('-') => {
                out.push(Token::SlashDash);
                i += 2;
            }
            '{' => {
                out.push(Token::Open);
                i += 1;
            }
            '}' => {
                out.push(Token::Close);
                i += 1;
            }
            '=' => {
                out.push(Token::Equals);
                i += 1;
            }
            '(' | ')' => i += 1,
            '"' => {
                let (value, end) = quoted(&chars, i + 1);
                out.push(Token::Str(value));
                i = end;
            }
            'r' if matches!(next, Some('"' | '#')) && raw_start(&chars, i + 1).is_some() => {
                let (hashes, start) = raw_start(&chars, i + 1).expect("checked above");
                let (value, end) = raw(&chars, start, hashes);
                out.push(Token::Str(value));
                i = end;
            }
            _ => {
                let start = i;
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], '{' | '}' | '=' | ';' | '"' | '(' | ')')
                {
                    i += 1;
                }
                out.push(Token::Word(chars[start..i].iter().collect()));
            }
        }
    }
    out
}

/// After an `r`: the number of `#` and where the string body starts, if this is a raw string.
fn raw_start(chars: &[char], mut i: usize) -> Option<(usize, usize)> {
    let mut hashes = 0;
    while chars.get(i) == Some(&'#') {
        hashes += 1;
        i += 1;
    }
    (chars.get(i) == Some(&'"')).then_some((hashes, i + 1))
}

/// The body of a raw string and the index after it.
fn raw(chars: &[char], start: usize, hashes: usize) -> (String, usize) {
    let mut i = start;
    while i < chars.len() {
        if chars[i] == '"' && (1..=hashes).all(|n| chars.get(i + n) == Some(&'#')) {
            return (chars[start..i].iter().collect(), i + 1 + hashes);
        }
        i += 1;
    }
    (chars[start..].iter().collect(), chars.len())
}

/// The body of a quoted string starting at `start` (after the opening quote), unescaped, and
/// the index after the closing quote.
fn quoted(chars: &[char], start: usize) -> (String, usize) {
    let mut value = String::new();
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '"' => return (value, i + 1),
            '\\' => {
                i += 1;
                match chars.get(i) {
                    Some('n') => value.push('\n'),
                    Some('r') => value.push('\r'),
                    Some('t') => value.push('\t'),
                    Some('b') => value.push('\u{8}'),
                    Some('f') => value.push('\u{c}'),
                    Some('u') if chars.get(i + 1) == Some(&'{') => {
                        let digits: String =
                            chars[i + 2..].iter().take_while(|c| **c != '}').collect();
                        if let Some(c) = u32::from_str_radix(&digits, 16)
                            .ok()
                            .and_then(char::from_u32)
                        {
                            value.push(c);
                        }
                        i += 2 + digits.chars().count();
                    }
                    Some(c) => value.push(*c),
                    None => break,
                }
                i += 1;
            }
            c => {
                value.push(c);
                i += 1;
            }
        }
    }
    (value, chars.len())
}

/// The top-level `include` nodes of a config file, in order. Nodes disabled with `/-` and
/// includes nested in other blocks (which niri rejects) do not count.
fn includes(text: &str) -> Vec<Include> {
    let mut found = Vec::new();
    let mut depth = 0usize;
    // The tokens of the node being read, when it is a top-level `include`.
    let mut current: Option<Vec<Token>> = None;
    let mut at_start = true;
    let mut disabled = false;
    let mut flush = |current: &mut Option<Vec<Token>>| {
        if let Some(node) = current.take()
            && let Some(Token::Str(path)) = node.into_iter().find(|t| matches!(t, Token::Str(_)))
        {
            found.push(Include { path });
        }
    };
    let mut iter = tokens(text).into_iter().peekable();
    while let Some(token) = iter.next() {
        match token {
            Token::End => {
                flush(&mut current);
                if depth == 0 {
                    disabled = false;
                }
                at_start = true;
            }
            Token::SlashDash if at_start => disabled = true,
            Token::Open => {
                flush(&mut current);
                depth += 1;
                at_start = true;
            }
            Token::Close => {
                flush(&mut current);
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    disabled = false;
                }
                at_start = true;
            }
            Token::Word(word) if at_start && depth == 0 && !disabled && word == "include" => {
                current = Some(Vec::new());
                at_start = false;
            }
            token => {
                at_start = false;
                if let Some(node) = current.as_mut() {
                    // `include /- "x.kdl"`: the argument after a slashdash is not there.
                    if matches!(token, Token::SlashDash) {
                        iter.next();
                    } else if !matches!(token, Token::Equals) {
                        node.push(token);
                    }
                }
            }
        }
    }
    flush(&mut current);
    found
}

/// Where niri reads its config: `$NIRI_CONFIG`, else the user's file, else the system one.
pub fn niri_config() -> PathBuf {
    if let Some(path) = std::env::var_os("NIRI_CONFIG").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    let user = super::config_home().join("niri/config.kdl");
    let system = PathBuf::from("/etc/niri/config.kdl");
    if !user.exists() && system.exists() {
        system
    } else {
        user
    }
}

/// `path` as niri resolves an include: `~/` is the home directory, a relative path is
/// relative to the including file.
fn resolve(including: &Path, path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return Path::new(&home).join(rest);
    }
    including.parent().unwrap_or(Path::new("/")).join(path)
}

/// A path that compares equal for the same file even when it does not exist yet.
fn canonical(path: &Path) -> PathBuf {
    if let Ok(path) = path.canonicalize() {
        return path;
    }
    match (
        path.parent().and_then(|p| p.canonicalize().ok()),
        path.file_name(),
    ) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

/// Whether the config at `config`, or a file it includes (to any depth), includes `target`.
pub fn includes_file(config: &Path, target: &Path) -> bool {
    fn walk(file: &Path, target: &Path, seen: &mut HashSet<PathBuf>) -> bool {
        // Niri allows only a few levels of includes, and a cycle would never end.
        if seen.len() >= 16 || !seen.insert(canonical(file)) {
            return false;
        }
        let Ok(text) = std::fs::read_to_string(file) else {
            return false;
        };
        includes(&text).into_iter().any(|include| {
            let path = resolve(file, &include.path);
            canonical(&path) == *target || walk(&path, target, seen)
        })
    }
    walk(config, &canonical(target), &mut HashSet::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shortcuts::trigger::Trigger;

    fn bind(app: &str, id: &str, trigger: &str) -> Bind {
        Bind {
            app_id: app.into(),
            shortcut_id: id.into(),
            trigger: Trigger::parse(trigger).unwrap(),
        }
    }

    #[test]
    fn strings_are_escaped() {
        assert_eq!(quote("plain"), "\"plain\"");
        assert_eq!(quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(quote("two\nlines\ttab"), "\"two\\nlines\\ttab\"");
        assert_eq!(quote("\u{7}\u{7f}\u{2028}"), "\"\\u{7}\\u{7f}\\u{2028}\"");
        assert_eq!(quote("café"), "\"café\"");
    }

    #[test]
    fn a_hostile_id_cannot_leave_its_string() {
        let id = "x\"; spawn \"rm\" \"-rf\"; \"";
        let out = render(
            &[bind("org.example.App", id, "CTRL+a")],
            Path::new("/usr/bin/portal"),
            Mode::Tap,
        );
        // The quote that would end the argument is escaped, so one spawn remains.
        assert!(out.contains(r#""x\"; spawn \"rm\" \"-rf\"; \"""#), "{out}");
        assert_eq!(out.matches("spawn ").count(), 2);
        assert_eq!(
            out.lines().filter(|l| l.contains("repeat=false")).count(),
            1
        );
    }

    #[test]
    fn taps_spawn_the_activation() {
        let out = render(
            &[
                bind("org.example.App", "toggle", "CTRL+SHIFT+a"),
                bind("org.example.Other", "go", "LOGO+x"),
            ],
            Path::new("/usr/lib/xdg-desktop-portal-gpui"),
            Mode::Tap,
        );
        assert!(out.contains(
            "    Ctrl+Shift+A repeat=false { spawn \"/usr/lib/xdg-desktop-portal-gpui\" \
             \"--activate\" \"org.example.App\" \"toggle\"; }\n"
        ));
        assert!(out.contains("    Super+X repeat=false {"));
        assert!(out.contains("binds {\n"));
        assert!(out.ends_with("}\n"));
    }

    #[test]
    fn releases_spawn_the_deactivation() {
        let out = render(
            &[bind("org.example.App", "talk", "CTRL+ALT+space")],
            Path::new("/bin/portal"),
            Mode::PressRelease,
        );
        assert!(out.contains(
            "    Ctrl+Alt+space { press { spawn \"/bin/portal\" \"--activate\" \
             \"org.example.App\" \"talk\"; } release { spawn \"/bin/portal\" \
             \"--deactivate\" \"org.example.App\" \"talk\"; } }\n"
        ));
        assert!(!out.contains("repeat"));
    }

    #[test]
    fn no_binds_leave_only_the_header() {
        let out = render(&[], Path::new("/bin/portal"), Mode::Tap);
        assert!(out.lines().all(|l| l.starts_with("//")));
    }

    #[test]
    fn the_include_line_quotes_the_path() {
        assert_eq!(
            include_line(
                Path::new("/srv/x/niri-shortcuts.kdl"),
                Some(Path::new("/home/me"))
            ),
            "include optional=true \"/srv/x/niri-shortcuts.kdl\""
        );
    }

    #[test]
    fn the_include_line_writes_a_file_under_home_with_a_tilde() {
        let line = include_line(
            Path::new("/home/me/.config/x/niri-shortcuts.kdl"),
            Some(Path::new("/home/me")),
        );
        assert_eq!(
            line,
            "include optional=true \"~/.config/x/niri-shortcuts.kdl\""
        );
        // The pasted line parses back to the same include.
        assert_eq!(
            paths(&line),
            vec!["~/.config/x/niri-shortcuts.kdl".to_string()]
        );
    }

    fn paths(text: &str) -> Vec<String> {
        includes(text).into_iter().map(|i| i.path).collect()
    }

    #[test]
    fn includes_are_found_at_the_top_level_only() {
        let config = r##"
            // include "comment.kdl"
            /* include "block.kdl" */
            include "plain.kdl"
            include optional=true "/abs/optional.kdl"; include r#"raw "x".kdl"#
            /- include "disabled.kdl"
            binds {
                Mod+T { spawn "include" "in-args.kdl"; }
            }
            layout { include "nested.kdl" }
            include "esc\"aped.kdl"
        "##;
        assert_eq!(
            paths(config),
            [
                "plain.kdl",
                "/abs/optional.kdl",
                "raw \"x\".kdl",
                "esc\"aped.kdl"
            ]
        );
    }

    #[test]
    fn a_disabled_block_does_not_hide_the_next_include() {
        let config = "/- layout {\n gaps 4\n}\ninclude \"after.kdl\"\n";
        assert_eq!(paths(config), ["after.kdl"]);
    }

    #[test]
    fn includes_resolve_like_niri() {
        assert_eq!(
            resolve(Path::new("/home/me/.config/niri/config.kdl"), "a/b.kdl"),
            Path::new("/home/me/.config/niri/a/b.kdl")
        );
        assert_eq!(
            resolve(Path::new("/home/me/.config/niri/config.kdl"), "/abs.kdl"),
            Path::new("/abs.kdl")
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("portal-gpui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_include_is_found_through_nested_files() {
        let dir = scratch("nested");
        let target = dir.join("shortcuts/niri-shortcuts.kdl");
        std::fs::write(
            dir.join("config.kdl"),
            "include \"parts/binds.kdl\"\ninclude optional=true \"missing.kdl\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("parts")).unwrap();
        std::fs::write(
            dir.join("parts/binds.kdl"),
            // Relative to the including file, with a `..`; the target does not exist yet.
            "include optional=true \"../shortcuts/niri-shortcuts.kdl\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("shortcuts")).unwrap();
        assert!(includes_file(&dir.join("config.kdl"), &target));

        std::fs::write(dir.join("parts/binds.kdl"), "// nothing\n").unwrap();
        assert!(!includes_file(&dir.join("config.kdl"), &target));
        assert!(!includes_file(&dir.join("absent.kdl"), &target));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn include_cycles_end() {
        let dir = scratch("cycle");
        std::fs::write(dir.join("a.kdl"), "include \"b.kdl\"\n").unwrap();
        std::fs::write(dir.join("b.kdl"), "include \"a.kdl\"\n").unwrap();
        assert!(!includes_file(&dir.join("a.kdl"), &dir.join("c.kdl")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
