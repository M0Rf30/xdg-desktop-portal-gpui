//! Finding the keys the user's own sway config binds, so a runtime bind never replaces one.
//!
//! `bindsym` over IPC silently overwrites a bind on the same key, and sway has no request that
//! lists the binds in force. What it does hand out is the text of the config file
//! (`GET_CONFIG`), so the keys of the default mode are read from there and from the files it
//! includes, after the same `set $variable` substitution sway does. A bind made later
//! through `swaymsg` is not seen.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use super::trigger::canonical_key;

/// How deep `include` lines are followed.
const MAX_DEPTH: usize = 8;

/// The modifier `name` as the canonical word shared by every spelling sway reads.
fn modifier(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().as_str() {
        "shift" => "shift",
        "caps" => "caps",
        "control" | "ctrl" => "ctrl",
        "mod1" | "alt" => "alt",
        "mod2" => "mod2",
        "mod3" => "mod3",
        "mod4" | "super" | "logo" => "logo",
        "mod5" => "mod5",
        _ => return None,
    })
}

/// A key combination (`$mod+Shift+a`, `Mod4+Shift+a`) as its modifiers, sorted, and its key,
/// by the name triggers use and lowercase, so that two spellings of one combination are equal
/// (`Prior` and `Page_Up`). `None` when a part is not understood.
pub fn canonical(combo: &str) -> Option<String> {
    let mut parts: Vec<&str> = combo.split('+').collect();
    let key = parts.pop().filter(|k| !k.is_empty())?;
    let mut mods = parts
        .into_iter()
        .map(modifier)
        .collect::<Option<Vec<_>>>()?;
    mods.sort_unstable();
    mods.dedup();
    mods.push("");
    let mut out = mods.join("+");
    out.push_str(&canonical_key(key).to_ascii_lowercase());
    Some(out)
}

/// Replaces the `$name` variables of `text`, longest names first as sway does.
fn substitute(text: &str, vars: &HashMap<String, String>) -> String {
    if !text.contains('$') {
        return text.to_owned();
    }
    let mut names: Vec<&String> = vars.keys().collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let mut out = text.to_owned();
    for name in names {
        out = out.replace(name.as_str(), &vars[name]);
    }
    out
}

/// A file an `include` line named.
#[derive(Debug, PartialEq, Eq)]
pub struct Included {
    /// The directory the file is in: sway resolves a relative `include` of the file against it.
    pub dir: PathBuf,
    /// The text of the file.
    pub text: String,
}

/// Where sway looks for its config and for what a relative `include` of it names.
pub fn config_dir() -> PathBuf {
    super::config_home().join("sway")
}

/// The canonical combinations the default mode of `config`, a file in `base`, binds with
/// `bindsym`. `include` turns the argument of an `include` line and the directory of the file
/// holding it into the files it names.
pub fn bindings(
    config: &str,
    base: &Path,
    include: &mut dyn FnMut(&str, &Path) -> Vec<Included>,
) -> HashSet<String> {
    let mut found = HashSet::new();
    let mut vars = HashMap::new();
    scan(config, base, &mut vars, &mut found, include, 0);
    found
}

/// The lines of `config`, those ending in a backslash joined with the next one as sway does.
fn logical_lines(config: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pending = String::new();
    for line in config.lines() {
        match line.strip_suffix('\\') {
            Some(head) => pending.push_str(head),
            None => {
                pending.push_str(line);
                lines.push(std::mem::take(&mut pending));
            }
        }
    }
    if !pending.is_empty() {
        lines.push(pending);
    }
    lines
}

fn scan(
    config: &str,
    base: &Path,
    vars: &mut HashMap<String, String>,
    found: &mut HashSet<String>,
    include: &mut dyn FnMut(&str, &Path) -> Vec<Included>,
    depth: usize,
) {
    // The open blocks, innermost last, each as the words sway reads before the lines in it:
    // `bindsym --locked {` puts `bindsym --locked` before every key.
    let mut blocks: Vec<String> = Vec::new();
    let lines = logical_lines(config);
    let mut previous = Cow::Borrowed("");
    for line in &lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('}') {
            blocks.pop();
            continue;
        }
        // A brace on a line of its own opens the block of the line before.
        if line == "{" {
            blocks.push(previous.to_string());
            continue;
        }
        let full = match blocks.last() {
            Some(block) => Cow::Owned(format!("{block} {line}")),
            None => Cow::Borrowed(line),
        };
        if let Some(header) = full.strip_suffix('{') {
            blocks.push(header.trim_end().to_owned());
            continue;
        }
        let mut words = full.split_whitespace();
        let mut command = words.next().unwrap_or_default();
        // `mode "default"` spells out the default mode; the binds of any other mode are not
        // in force in it.
        if command == "mode" {
            let name = words.find(|w| *w != "--pango_markup").unwrap_or_default();
            let default = matches!(
                substitute(name, vars).as_str(),
                "default" | "\"default\"" | "'default'"
            );
            command = words.next().filter(|_| default).unwrap_or_default();
        }
        match command {
            "set" => {
                if let Some(name) = words.next()
                    && name.starts_with('$')
                {
                    let value = words.collect::<Vec<_>>().join(" ");
                    vars.insert(name.to_owned(), substitute(&value, vars));
                }
            }
            "include" if depth < MAX_DEPTH => {
                let argument = full.split_once("include").map_or("", |(_, rest)| rest);
                let pattern = substitute(argument.trim(), vars);
                for file in include(&pattern, base) {
                    scan(&file.text, &file.dir, vars, found, include, depth + 1);
                }
            }
            "bindsym" => {
                let combo = words.find(|w| !w.starts_with("--"));
                if let Some(combo) = combo.and_then(|c| canonical(&substitute(c, vars))) {
                    found.insert(combo);
                }
            }
            _ => {}
        }
        previous = full;
    }
}

/// Whether `name` matches `pattern`, where `*` stands for any run of characters and `?` for
/// one.
fn wildcard(pattern: &[char], name: &[char]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some(('*', rest)) => (0..=name.len()).any(|skip| wildcard(rest, &name[skip..])),
        Some(('?', rest)) => name.split_first().is_some_and(|(_, n)| wildcard(rest, n)),
        Some((c, rest)) => name
            .split_first()
            .is_some_and(|(n, tail)| n == c && wildcard(rest, tail)),
    }
}

/// The files an `include` line in a file of the directory `base` names: `~` and `$VAR` are
/// expanded, a relative path is looked up in `base`, and `*` and `?` work in the file name.
/// A symlink counts as the file it points to, whose directory is the one its own relative
/// includes are looked up in.
pub fn read_includes(pattern: &str, base: &Path) -> Vec<Included> {
    let pattern = pattern.trim().trim_matches(|c| c == '"' || c == '\'');
    let path = expand(pattern, base);
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let pattern: Vec<char> = name.chars().collect();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| wildcard(&pattern, &n.chars().collect::<Vec<_>>()))
        })
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|file| {
            let text = std::fs::read_to_string(&file).ok()?;
            let real = std::fs::canonicalize(&file).unwrap_or(file);
            let dir = real.parent()?.to_path_buf();
            Some(Included { dir, text })
        })
        .collect()
}

/// `~`, `$VAR` and `${VAR}` expanded, and a relative path put under `base`.
fn expand(pattern: &str, base: &Path) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    let text = match pattern.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
        _ => pattern.to_owned(),
    };
    // One pass over the pattern: a `$` inside a value is not expanded again.
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(start) = rest.find('$') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let (name, tail) = match after.strip_prefix('{').and_then(|r| r.split_once('}')) {
            Some((name, tail)) => (name, tail),
            None => {
                let len = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                after.split_at(len)
            }
        };
        out.push_str(&std::env::var(name).unwrap_or_default());
        rest = tail;
    }
    out.push_str(rest);
    base.join(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str, _: &Path) -> Vec<Included> {
        Vec::new()
    }

    fn base() -> PathBuf {
        PathBuf::from("/home/u/.config/sway")
    }

    fn included(text: &str) -> Included {
        Included {
            dir: base(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn spellings_of_one_combination_are_equal() {
        let same = [
            "Mod4+Shift+a",
            "Shift+Mod4+A",
            "Super+shift+a",
            "shift+logo+a",
        ];
        for text in same {
            assert_eq!(canonical(text).as_deref(), Some("logo+shift+a"), "{text}");
        }
        assert_eq!(canonical("Ctrl+Mod1+t"), canonical("Control+Alt+t"));
        assert_eq!(canonical("Return").as_deref(), Some("return"));
        assert_eq!(canonical("Mod4+Prior"), canonical("Mod4+Page_Up"));
        assert_eq!(canonical("Mod4+KP_Next"), canonical("Mod4+KP_Page_Down"));
        assert_ne!(canonical("Mod4+a"), canonical("Mod1+a"));
    }

    #[test]
    fn combinations_with_unknown_parts_are_not_read() {
        assert_eq!(canonical("Hyper+a"), None);
        assert_eq!(canonical("Mod4+"), None);
        assert_eq!(canonical(""), None);
    }

    #[test]
    fn a_key_of_our_own_matches_the_users_spelling() {
        use crate::shortcuts::trigger::Trigger;
        let ours = Trigger::parse("LOGO+SHIFT+a").unwrap().sway();
        assert_eq!(canonical(&ours), canonical("Super+shift+A"));
    }

    #[test]
    fn default_mode_binds_are_read_with_their_variables() {
        let config = "\
# the usual
set $mod Mod4
set $term foot
bindsym $mod+Return exec $term
bindsym --release $mod+Shift+e exec swaynag
bindsym --locked XF86AudioMute exec pactl
bindcode 133 exec foo
";
        let found = bindings(config, &base(), &mut none);
        assert_eq!(
            found,
            HashSet::from([
                "logo+return".to_owned(),
                "logo+shift+e".to_owned(),
                "xf86audiomute".to_owned(),
            ])
        );
    }

    #[test]
    fn longer_variable_names_win_over_their_prefixes() {
        let config = "set $m Mod1\nset $mod Mod4\nbindsym $mod+x exec y\nbindsym $m+x exec y\n";
        let found = bindings(config, &base(), &mut none);
        assert!(found.contains("logo+x"));
        assert!(found.contains("alt+x"));
    }

    #[test]
    fn binds_in_other_modes_and_blocks_are_not_the_default_mode() {
        let config = "\
set $mod Mod4
mode \"resize\" {
    bindsym Left resize shrink width 10px
    bindsym Escape mode \"default\"
}
bar {
    bindsym button4 nop
}
bindsym $mod+r mode \"resize\"
";
        let found = bindings(config, &base(), &mut none);
        assert_eq!(found, HashSet::from(["logo+r".to_owned()]));
    }

    #[test]
    fn blocks_and_the_spelled_out_default_mode_are_expanded() {
        let config = "\
set $mod Mod4
bindsym --locked {
    XF86AudioMute exec pactl
    $mod+a exec a
}
mode \"default\" {
    bindsym $mod+b exec b
    bindsym {
        $mod+c exec c
    }
}
mode \"resize\"
{
    bindsym {
        Left resize shrink width 10px
    }
}
bindsym $mod+d exec d
";
        let found = bindings(config, &base(), &mut none);
        let expected = ["xf86audiomute", "logo+a", "logo+b", "logo+c", "logo+d"];
        assert_eq!(found, HashSet::from(expected.map(str::to_owned)));
    }

    #[test]
    fn included_files_are_read_with_the_variables_so_far() {
        let mut asked = Vec::new();
        let mut include = |pattern: &str, _: &Path| {
            asked.push(pattern.to_owned());
            vec![included("bindsym $mod+b exec browser\n")]
        };
        let config = "set $mod Mod4\ninclude /etc/sway/config.d/*\nbindsym $mod+t exec term\n";
        let found = bindings(config, &base(), &mut include);
        assert_eq!(asked, ["/etc/sway/config.d/*"]);
        assert_eq!(
            found,
            HashSet::from(["logo+b".to_owned(), "logo+t".to_owned()])
        );
    }

    #[test]
    fn an_include_that_includes_itself_ends() {
        let mut include =
            |_: &str, _: &Path| vec![included("include loop\nbindsym Mod4+x exec y\n")];
        let found = bindings("include loop\n", &base(), &mut include);
        assert_eq!(found, HashSet::from(["logo+x".to_owned()]));
    }

    #[test]
    fn an_include_is_asked_for_in_the_directory_of_the_file_that_has_it() {
        let nested = base().join("sub");
        let mut asked = Vec::new();
        let mut include = |pattern: &str, from: &Path| {
            asked.push((pattern.to_owned(), from.to_path_buf()));
            match pattern {
                "sub/a.conf" => vec![Included {
                    dir: base().join("sub"),
                    text: "include b.conf\n".to_owned(),
                }],
                _ => vec![included("bindsym Mod1+F7 exec y\n")],
            }
        };
        let found = bindings("include sub/a.conf\n", &base(), &mut include);
        assert_eq!(
            asked,
            [
                ("sub/a.conf".to_owned(), base()),
                ("b.conf".to_owned(), nested)
            ]
        );
        assert_eq!(found, HashSet::from(["alt+f7".to_owned()]));
    }

    /// `sub/b.conf` is what `sub/a.conf` includes, not the `b.conf` next to the main config,
    /// also when `a.conf` is reached through a symlink.
    #[test]
    fn nested_relative_includes_read_the_file_sway_reads() {
        let dir = std::env::temp_dir().join(format!("xdpg-swaycfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("b.conf"), "bindsym Mod1+F8 exec decoy\n").unwrap();
        std::fs::write(dir.join("sub/b.conf"), "bindsym Mod1+F7 exec nested\n").unwrap();
        std::fs::write(dir.join("sub/a.conf"), "include b.conf\n").unwrap();
        std::os::unix::fs::symlink(dir.join("sub/a.conf"), dir.join("link.conf")).unwrap();
        let direct = bindings("include sub/a.conf\n", &dir, &mut read_includes);
        let linked = bindings("include link.conf\n", &dir, &mut read_includes);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(direct, HashSet::from(["alt+f7".to_owned()]));
        assert_eq!(linked, HashSet::from(["alt+f7".to_owned()]));
    }

    #[test]
    fn wildcards_match_file_names() {
        let matches = |p: &str, n: &str| {
            wildcard(
                &p.chars().collect::<Vec<_>>(),
                &n.chars().collect::<Vec<_>>(),
            )
        };
        assert!(matches("*", "anything"));
        assert!(matches("*.conf", "a.conf"));
        assert!(!matches("*.conf", "a.conf.bak"));
        assert!(matches("50-?.conf", "50-x.conf"));
        assert!(!matches("50-?.conf", "50-xy.conf"));
        assert!(matches("config", "config"));
        assert!(!matches("config", "config2"));
    }
}
