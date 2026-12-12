//! Finding the keys the user's own sway config binds, so a runtime bind never replaces one.
//!
//! `bindsym` over IPC silently overwrites a bind on the same key, and sway has no request that
//! lists the binds in force. What it does hand out is the text of the config file
//! (`GET_CONFIG`), so the keys of the default mode are read from there and from the files it
//! includes, after the same `set $variable` substitution sway does. A bind made later
//! through `swaymsg` is not seen.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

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
/// lowercase, so that two spellings of one combination are equal. `None` when a part is not
/// understood.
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
    out.push_str(&key.to_ascii_lowercase());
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

/// The canonical combinations the default mode of `config` binds with `bindsym`. `include`
/// turns the argument of an `include` line into the texts of the files it names.
pub fn bindings(config: &str, include: &mut dyn FnMut(&str) -> Vec<String>) -> HashSet<String> {
    let mut found = HashSet::new();
    let mut vars = HashMap::new();
    scan(config, &mut vars, &mut found, include, 0);
    found
}

fn scan(
    config: &str,
    vars: &mut HashMap<String, String>,
    found: &mut HashSet<String>,
    include: &mut dyn FnMut(&str) -> Vec<String>,
    depth: usize,
) {
    // Inside `mode "x" {`, `bar {` and the like the binds are not the default mode's.
    let mut nested = 0usize;
    for line in config.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('}') {
            nested = nested.saturating_sub(1);
            continue;
        }
        let opens = line.ends_with('{');
        let mut words = line.split_whitespace();
        let command = words.next().unwrap_or_default();
        if opens {
            nested += 1;
        }
        if nested > 0 {
            continue;
        }
        match command {
            "set" => {
                let (Some(name), rest) = (words.next(), words.collect::<Vec<_>>().join(" ")) else {
                    continue;
                };
                if name.starts_with('$') {
                    vars.insert(name.to_owned(), substitute(&rest, vars));
                }
            }
            "include" if depth < MAX_DEPTH => {
                let pattern = substitute(line["include".len()..].trim(), vars);
                for text in include(&pattern) {
                    scan(&text, vars, found, include, depth + 1);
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

/// The texts of the files an `include` line of the user's config names: `~` and `$VAR` are
/// expanded, a relative path is looked up in sway's config directory, and `*` and `?` work in
/// the file name.
pub fn read_includes(pattern: &str) -> Vec<String> {
    let pattern = pattern.trim().trim_matches(|c| c == '"' || c == '\'');
    let path = expand(pattern);
    let (dir, name) = match path.rsplit_once('/') {
        Some((dir, name)) => (PathBuf::from(if dir.is_empty() { "/" } else { dir }), name),
        None => return Vec::new(),
    };
    let pattern: Vec<char> = name.chars().collect();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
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
        .filter_map(|file| std::fs::read_to_string(file).ok())
        .collect()
}

/// `~`, `$VAR` and `${VAR}` expanded, and a relative path put under `$XDG_CONFIG_HOME/sway`.
fn expand(pattern: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut text = match pattern.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
        _ => pattern.to_owned(),
    };
    while let Some(start) = text.find('$') {
        let rest = &text[start + 1..];
        let (name, end) = match rest.strip_prefix('{').and_then(|r| r.split_once('}')) {
            Some((name, _)) => (name.to_owned(), start + name.len() + 3),
            None => {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                let end = start + 1 + name.len();
                (name, end)
            }
        };
        let value = std::env::var(&name).unwrap_or_default();
        text.replace_range(start..end, &value);
    }
    if text.starts_with('/') {
        text
    } else {
        format!("{}/sway/{text}", super::config_home().display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Vec<String> {
        Vec::new()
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
        let found = bindings(config, &mut none);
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
        let found = bindings(config, &mut none);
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
        let found = bindings(config, &mut none);
        assert_eq!(found, HashSet::from(["logo+r".to_owned()]));
    }

    #[test]
    fn included_files_are_read_with_the_variables_so_far() {
        let mut asked = Vec::new();
        let mut include = |pattern: &str| {
            asked.push(pattern.to_owned());
            vec!["bindsym $mod+b exec browser\n".to_owned()]
        };
        let config = "set $mod Mod4\ninclude /etc/sway/config.d/*\nbindsym $mod+t exec term\n";
        let found = bindings(config, &mut include);
        assert_eq!(asked, ["/etc/sway/config.d/*"]);
        assert_eq!(
            found,
            HashSet::from(["logo+b".to_owned(), "logo+t".to_owned()])
        );
    }

    #[test]
    fn an_include_that_includes_itself_ends() {
        let mut include = |_: &str| vec!["include loop\nbindsym Mod4+x exec y\n".to_owned()];
        let found = bindings("include loop\n", &mut include);
        assert_eq!(found, HashSet::from(["logo+x".to_owned()]));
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
