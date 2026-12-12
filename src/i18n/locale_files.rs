//! Parity of the files under `locales/`: every language has every portal's file, with
//! the same keys, the same `%{placeholders}` and no empty text as English.
//!
//! Files are read from the source tree with the loader the `i18n!` macro uses, so a file
//! that does not compile in does not pass here either.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

type Strings = BTreeMap<String, String>;

fn locales_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("locales")
}

/// The portal directories, sorted.
fn portals() -> Vec<String> {
    let mut portals: Vec<String> = fs::read_dir(locales_dir())
        .expect("locales/")
        .map(|entry| entry.expect("locales/ entry"))
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    portals.sort();
    portals
}

/// Every language that has a file in any portal directory, `en` first.
fn languages(portals: &[String]) -> Vec<String> {
    let mut found = BTreeSet::new();
    for portal in portals {
        for entry in fs::read_dir(locales_dir().join(portal)).expect("portal directory") {
            let path = entry.expect("locale entry").path();
            assert_eq!(
                path.extension().and_then(|e| e.to_str()),
                Some("yml"),
                "{}: locale files are .yml",
                path.display()
            );
            found.insert(path.file_stem().unwrap().to_string_lossy().into_owned());
        }
    }
    assert!(found.remove("en"), "locales/*/en.yml is the source");
    let mut all = vec!["en".to_owned()];
    all.extend(found);
    all
}

/// The flattened `namespace.key → text` of one file, as the macro reads it.
fn load(portal: &str, language: &str) -> Result<Strings, String> {
    let file = Path::new(portal).join(format!("{language}.yml"));
    let dir = locales_dir().display().to_string();
    let mut locales =
        rust_i18n::try_load_locales(&dir, |path| !Path::new(path).ends_with(&file), true)?;
    locales
        .remove(language)
        .ok_or_else(|| format!("{}: no translations in it", file.display()))
}

/// The `%{name}`s of a text, sorted, one entry per use. `Err` for a malformed one.
fn placeholders(text: &str) -> Result<Vec<&str>, String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("%{") {
        let after = &rest[start + 2..];
        let end = after.find('}').ok_or("unterminated %{")?;
        let name = &after[..end];
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(format!("odd placeholder %{{{name}}}"));
        }
        found.push(name);
        rest = &after[end + 1..];
    }
    found.sort_unstable();
    Ok(found)
}

/// Problems per language, as `language: portal: what`.
fn problems(check: impl Fn(&str, &str, &Strings, &Strings) -> Vec<String>) -> Vec<String> {
    let portals = portals();
    let languages = languages(&portals);
    let mut out = Vec::new();
    for portal in &portals {
        let english = load(portal, "en").unwrap_or_else(|e| panic!("{portal}/en.yml: {e}"));
        for language in languages.iter().filter(|l| *l != "en") {
            if !locales_dir()
                .join(portal)
                .join(format!("{language}.yml"))
                .exists()
            {
                continue;
            }
            match load(portal, language) {
                Ok(strings) => out.extend(
                    check(language, portal, &english, &strings)
                        .into_iter()
                        .map(|what| format!("{language}: {portal}: {what}")),
                ),
                Err(e) => out.push(format!("{language}: {portal}: {e}")),
            }
        }
    }
    out
}

fn assert_clean(what: &str, problems: Vec<String>) {
    assert!(
        problems.is_empty(),
        "{what}: {} problem(s), languages {:?}\n{}",
        problems.len(),
        problems
            .iter()
            .filter_map(|p| p.split(':').next())
            .collect::<BTreeSet<_>>(),
        problems.join("\n")
    );
}

#[test]
fn english_is_well_formed() {
    let mut bad = Vec::new();
    for portal in portals() {
        let strings = load(&portal, "en").unwrap_or_else(|e| panic!("{portal}/en.yml: {e}"));
        for (key, text) in &strings {
            if key != "_version" && text.trim().is_empty() {
                bad.push(format!("en: {portal}: {key} is empty"));
            }
            if let Err(e) = placeholders(text) {
                bad.push(format!("en: {portal}: {key}: {e}"));
            }
        }
        if strings.get("_version").map(String::as_str) != Some("1") {
            bad.push(format!("en: {portal}: not `_version: 1`"));
        }
    }
    assert_clean("English", bad);
}

#[test]
fn every_language_has_every_portal() {
    let portals = portals();
    let mut missing = Vec::new();
    for language in languages(&portals) {
        for portal in &portals {
            if !locales_dir()
                .join(portal)
                .join(format!("{language}.yml"))
                .exists()
            {
                missing.push(format!("{language}: {portal}: no {language}.yml"));
            }
        }
    }
    assert_clean("missing files", missing);
}

#[test]
fn locale_files_are_named_by_bcp47_tag() {
    // `pt-BR`, `sr-Latn`, `zh-CN`: lowercase language, Titlecase script, UPPERCASE region.
    // The negotiation compares case-insensitively but a file `zh_CN.yml` would never match.
    let portals = portals();
    let bad: Vec<String> = languages(&portals)
        .into_iter()
        .filter(|name| {
            let mut parts = name.split('-');
            let language = parts.next().unwrap();
            let ok_language = (2..=3).contains(&language.len())
                && language.bytes().all(|b| b.is_ascii_lowercase());
            let ok_rest = parts.all(|part| match part.len() {
                4 => {
                    part.starts_with(|c: char| c.is_ascii_uppercase())
                        && part[1..].bytes().all(|b| b.is_ascii_lowercase())
                }
                2 => part.bytes().all(|b| b.is_ascii_uppercase()),
                _ => false,
            });
            !(ok_language && ok_rest)
        })
        .collect();
    assert!(bad.is_empty(), "not BCP 47 tags: {bad:?}");
}

#[test]
fn every_language_is_selectable() {
    // The tag a POSIX locale `ll_RR` would turn into must be able to name each file.
    let portals = portals();
    let available: Vec<String> = languages(&portals);
    let available: Vec<&str> = available.iter().map(String::as_str).collect();
    for name in &available {
        let env = |var: &str| (var == "LANG").then(|| name.replace('-', "_"));
        assert_eq!(
            super::negotiate(env, &available),
            Some(*name),
            "LANG={} does not select {name}",
            name.replace('-', "_")
        );
    }
}

#[test]
fn same_keys_as_english() {
    assert_clean(
        "keys",
        problems(|_, _, english, strings| {
            let mut out = Vec::new();
            out.extend(
                english
                    .keys()
                    .filter(|key| !strings.contains_key(*key))
                    .map(|key| format!("missing {key}")),
            );
            out.extend(
                strings
                    .keys()
                    .filter(|key| !english.contains_key(*key))
                    .map(|key| format!("extra {key}")),
            );
            out
        }),
    );
}

#[test]
fn same_placeholders_as_english() {
    assert_clean(
        "placeholders",
        problems(|_, _, english, strings| {
            let mut out = Vec::new();
            for (key, source) in english {
                let Some(text) = strings.get(key) else {
                    continue;
                };
                match (placeholders(source), placeholders(text)) {
                    (Ok(want), Ok(have)) if want != have => {
                        out.push(format!("{key}: has {have:?}, English {want:?}"));
                    }
                    (_, Err(e)) => out.push(format!("{key}: {e}")),
                    _ => {}
                }
            }
            out
        }),
    );
}

#[test]
fn no_empty_translations() {
    assert_clean(
        "empty text",
        problems(|_, _, _, strings| {
            strings
                .iter()
                .filter(|(key, text)| *key != "_version" && text.trim().is_empty())
                .map(|(key, _)| format!("{key} is empty"))
                .collect()
        }),
    );
}
