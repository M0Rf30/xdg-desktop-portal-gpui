//! Picks the UI language from the environment the same way gettext does: the first of
//! `LANGUAGE` (a `:` list), `LC_ALL`, `LC_MESSAGES` and `LANG` that names a language we have.

/// Sets the locale `t!` translates into; English when nothing matches.
pub fn init() {
    let available = rust_i18n::available_locales!();
    let wanted = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .flat_map(|value| value.split(':').map(str::to_owned).collect::<Vec<_>>());
    let locale = wanted
        .filter_map(|value| candidates(&value))
        .flatten()
        .find(|tag| available.iter().any(|have| have == tag))
        .unwrap_or_else(|| "en".to_owned());
    rust_i18n::set_locale(&locale);
}

/// `it_IT.UTF-8@euro` → `it-IT`, then `it`. `C` and `POSIX` name no language.
fn candidates(value: &str) -> Option<[String; 2]> {
    let tag = value.split(['.', '@']).next()?;
    if tag.is_empty() || tag == "C" || tag == "POSIX" {
        return None;
    }
    let language = tag.split(['_', '-']).next()?.to_owned();
    Some([tag.replace('_', "-"), language])
}

#[cfg(test)]
mod tests {
    use super::candidates;

    #[test]
    fn strips_encoding_and_modifier() {
        assert_eq!(
            candidates("it_IT.UTF-8@euro"),
            Some(["it-IT".to_owned(), "it".to_owned()])
        );
        assert_eq!(candidates("C.UTF-8"), None);
        assert_eq!(candidates(""), None);
    }
}
