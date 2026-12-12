//! Picks the UI language the way gettext does, from the environment, and tells the widgets
//! whether it is written right to left.
//!
//! The language list is `LANGUAGE` (a `:` list) when the locale (`LC_ALL`, `LC_MESSAGES`,
//! `LANG`, first one set) is not `C` or `POSIX`, and the locale alone otherwise. Each entry
//! is tried with its fallbacks, `pt_BR` → `pt-BR` → `pt`, before the next one; an entry that
//! names `C` ends the search with English. Locale files are named by BCP 47 tag
//! (`pt-BR.yml`, `sr-Latn.yml`), so a POSIX name is first turned into the tag we ship:
//! `sr@latin` is `sr-Latn`, `zh_HK` is `zh-TW`, `nn` is `nb` while there is no `nn.yml`, and
//! `en_AU` is `en-GB`.

use std::sync::atomic::{AtomicBool, Ordering};

/// Every language there are translations for, from `locales/`, sorted. Kept apart from
/// `rust_i18n::available_locales!()`, which builds all the translations when called.
const LOCALES: &[&str] = include!(concat!(env!("OUT_DIR"), "/locales.rs"));

static RTL: AtomicBool = AtomicBool::new(false);

/// Sets the locale `t!` translates into (English when nothing matches) and the direction.
pub fn init() {
    let locale = negotiate(|name| std::env::var(name).ok(), LOCALES).unwrap_or("en");
    log::info!("language {locale}");
    rust_i18n::set_locale(locale);
    RTL.store(is_rtl(locale), Ordering::Relaxed);
}

/// Whether the chosen language is written right to left, so the dialogs mirror.
pub fn rtl() -> bool {
    RTL.load(Ordering::Relaxed)
}

/// Languages we ship, or may ship, that read right to left.
fn is_rtl(locale: &str) -> bool {
    let language = locale.split('-').next().unwrap_or(locale);
    matches!(
        language,
        "ar" | "fa" | "he" | "ur" | "ps" | "sd" | "ug" | "yi" | "dv" | "ckb"
    )
}

/// The first of `available` the environment asks for, `None` for English-by-default.
fn negotiate<'a>(env: impl Fn(&str) -> Option<String>, available: &[&'a str]) -> Option<&'a str> {
    let var = |name: &str| env(name).filter(|value| !value.is_empty());
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(var);
    // gettext ignores LANGUAGE in the C locale, so that `LANGUAGE=de` cannot translate a
    // session that asked for no translation.
    let honour_language = locale
        .as_deref()
        .is_some_and(|locale| locale != "C" && locale != "POSIX");
    let list = if honour_language {
        var("LANGUAGE").or(locale)
    } else {
        None
    };
    for entry in list.as_deref().unwrap_or("").split(':') {
        let Some(tag) = Tag::parse(entry) else {
            continue;
        };
        if tag.language == "c" || tag.language == "posix" {
            return None;
        }
        for candidate in tag.candidates() {
            if let Some(found) = available
                .iter()
                .find(|have| have.eq_ignore_ascii_case(&candidate))
            {
                return Some(found);
            }
        }
    }
    None
}

/// A POSIX locale name or BCP 47 tag taken apart: `sr_RS.UTF-8@latin`, `zh-Hant-TW`.
struct Tag {
    /// Lowercase, old codes (`iw`, `in`) already replaced.
    language: String,
    /// Titlecase, from the tag or from an `@latin` / `@cyrillic` modifier.
    script: Option<String>,
    /// Uppercase.
    region: Option<String>,
}

impl Tag {
    fn parse(entry: &str) -> Option<Tag> {
        let (name, modifier) = entry.split_once('@').unwrap_or((entry, ""));
        let name = name.split('.').next()?;
        let mut parts = name.split(['_', '-']);
        let language = parts.next()?.to_ascii_lowercase();
        if language.is_empty() {
            return None;
        }
        let language = match language.as_str() {
            "iw" => "he".to_owned(),
            "in" => "id".to_owned(),
            _ => language,
        };
        let (mut script, mut region) = (None, None);
        for part in parts {
            if part.len() == 4 && part.bytes().all(|b| b.is_ascii_alphabetic()) {
                script = Some(format!(
                    "{}{}",
                    part[..1].to_ascii_uppercase(),
                    part[1..].to_ascii_lowercase()
                ));
            } else if (part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()))
                || (part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()))
            {
                region = Some(part.to_ascii_uppercase());
            }
        }
        // glibc's modifiers for scripts: `sr@latin`, `sr@ijekavianlatin`, `uz@cyrillic`.
        let modifier = modifier.to_ascii_lowercase();
        if script.is_none() {
            if modifier.contains("latin") {
                script = Some("Latn".to_owned());
            } else if modifier.contains("cyrillic") {
                script = Some("Cyrl".to_owned());
            }
        }
        Some(Tag {
            language,
            script,
            region,
        })
    }

    /// File tags to try, most specific first.
    fn candidates(&self) -> Vec<String> {
        let language = self.language.as_str();
        let script = self.script.as_deref();
        let region = self.region.as_deref();
        let mut out = Vec::new();
        if let (Some(script), Some(region)) = (script, region) {
            out.push(format!("{language}-{script}-{region}"));
        }
        if let Some(region) = region {
            out.push(format!("{language}-{region}"));
        }
        // The variant we ship for a region or script we do not.
        match (language, script, region) {
            ("zh", Some("Hant"), _) | ("zh", _, Some("TW" | "HK" | "MO")) => {
                out.push("zh-TW".to_owned());
            }
            ("zh", ..) => out.push("zh-CN".to_owned()),
            ("en", _, Some("GB" | "AU" | "NZ" | "IE" | "ZA" | "IN" | "HK" | "SG" | "MT")) => {
                out.push("en-GB".to_owned())
            }
            _ => {}
        }
        if let Some(script) = script {
            out.push(format!("{language}-{script}"));
        }
        out.push(language.to_owned());
        // Norwegian: Bokmål is what we ship; `no` means it, and Nynorsk readers read it.
        match language {
            "no" => out.push("nb".to_owned()),
            "nb" => out.push("no".to_owned()),
            "nn" => out.extend(["nb".to_owned(), "no".to_owned()]),
            _ => {}
        }
        out
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod locale_files;

#[cfg(test)]
mod locales_list {
    #[test]
    fn matches_what_rust_i18n_embeds() {
        let mut embedded: Vec<String> = rust_i18n::available_locales!()
            .iter()
            .map(|locale| locale.to_string())
            .collect();
        embedded.sort();
        assert_eq!(embedded, super::LOCALES);
    }
}
