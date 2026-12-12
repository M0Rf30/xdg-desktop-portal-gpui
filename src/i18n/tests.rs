use super::{is_rtl, negotiate};

const SHIPPED: &[&str] = &[
    "en", "en-GB", "de", "es", "pt", "pt-BR", "nb", "sr", "sr-Latn", "zh-CN", "zh-TW", "he", "ar",
    "ru", "it",
];

/// What `LANG=…` and friends pick among `available`, `en` when nothing does.
fn pick<'a>(env: &[(&str, &str)], available: &[&'a str]) -> &'a str {
    let env = |name: &str| {
        env.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    };
    negotiate(env, available).unwrap_or("en")
}

fn lang(value: &str) -> &'static str {
    pick(&[("LANG", value)], SHIPPED)
}

#[test]
fn strips_encoding_and_modifier() {
    assert_eq!(lang("it_IT.UTF-8@euro"), "it");
    assert_eq!(lang("de_DE@euro"), "de");
    assert_eq!(lang("de.ISO-8859-15"), "de");
}

#[test]
fn c_locale_is_english() {
    assert_eq!(lang("C"), "en");
    assert_eq!(lang("C.UTF-8"), "en");
    assert_eq!(lang("POSIX"), "en");
    assert_eq!(lang(""), "en");
    assert_eq!(pick(&[], SHIPPED), "en");
}

#[test]
fn language_list_is_ordered_and_falls_back_per_entry() {
    let env = [("LANG", "de_DE.UTF-8"), ("LANGUAGE", "xx:pt_PT:de")];
    assert_eq!(pick(&env, SHIPPED), "pt");
    let env = [("LANG", "de_DE.UTF-8"), ("LANGUAGE", "fr_CH:de")];
    // `fr` is not shipped in this fixture: the next entry wins, not English.
    assert_eq!(pick(&env, &["en", "de"]), "de");
}

#[test]
fn language_replaces_the_locale() {
    // As in gettext, LANGUAGE alone decides when it is honoured.
    let env = [("LANG", "de_DE.UTF-8"), ("LANGUAGE", "xx")];
    assert_eq!(pick(&env, SHIPPED), "en");
}

#[test]
fn language_is_ignored_in_the_c_locale() {
    assert_eq!(pick(&[("LANG", "C"), ("LANGUAGE", "de")], SHIPPED), "en");
    assert_eq!(
        pick(&[("LANG", "POSIX"), ("LANGUAGE", "de")], SHIPPED),
        "en"
    );
    assert_eq!(pick(&[("LANGUAGE", "de")], SHIPPED), "en");
    // C.UTF-8 is a locale of its own, as in glibc.
    assert_eq!(
        pick(&[("LANG", "C.UTF-8"), ("LANGUAGE", "de")], SHIPPED),
        "de"
    );
    // LC_ALL wins over LANG, so the C locale in LC_ALL silences LANGUAGE.
    let env = [("LC_ALL", "C"), ("LANG", "de_DE.UTF-8"), ("LANGUAGE", "de")];
    assert_eq!(pick(&env, SHIPPED), "en");
}

#[test]
fn locale_variables_have_gettext_precedence() {
    let env = [
        ("LANG", "de_DE"),
        ("LC_MESSAGES", "es_ES"),
        ("LC_ALL", "ru_RU"),
    ];
    assert_eq!(pick(&env, SHIPPED), "ru");
    let env = [("LANG", "de_DE"), ("LC_MESSAGES", "es_ES")];
    assert_eq!(pick(&env, SHIPPED), "es");
    // An empty variable is unset.
    let env = [("LC_ALL", ""), ("LANG", "de_DE")];
    assert_eq!(pick(&env, SHIPPED), "de");
}

#[test]
fn c_entry_ends_the_language_list() {
    let env = [("LANG", "de_DE"), ("LANGUAGE", "C:de")];
    assert_eq!(pick(&env, SHIPPED), "en");
    let env = [("LANG", "de_DE"), ("LANGUAGE", "it:C:de")];
    assert_eq!(pick(&env, SHIPPED), "it");
}

#[test]
fn serbian_latin() {
    assert_eq!(lang("sr@latin"), "sr-Latn");
    assert_eq!(lang("sr_RS@latin"), "sr-Latn");
    assert_eq!(lang("sr_RS.UTF-8@latin"), "sr-Latn");
    assert_eq!(lang("sr@ijekavianlatin"), "sr-Latn");
    assert_eq!(lang("sr-Latn-RS"), "sr-Latn");
    assert_eq!(lang("sr_Latn"), "sr-Latn");
    assert_eq!(lang("sr_RS"), "sr");
    assert_eq!(lang("sr@ijekavian"), "sr");
    assert_eq!(lang("sr-Cyrl"), "sr");
    // Without sr-Latn a Latin reader still gets Serbian.
    assert_eq!(pick(&[("LANG", "sr@latin")], &["en", "sr"]), "sr");
}

#[test]
fn chinese_variants() {
    for simplified in [
        "zh",
        "zh_CN",
        "zh_SG",
        "zh_CN.UTF-8",
        "zh-Hans",
        "zh_Hans_SG",
    ] {
        assert_eq!(lang(simplified), "zh-CN", "{simplified}");
    }
    for traditional in [
        "zh_TW",
        "zh_HK",
        "zh_MO",
        "zh_TW.UTF-8",
        "zh-Hant",
        "zh_Hant_HK",
    ] {
        assert_eq!(lang(traditional), "zh-TW", "{traditional}");
    }
}

#[test]
fn norwegian() {
    for name in ["nb", "nb_NO", "no", "no_NO", "nn", "nn_NO"] {
        assert_eq!(lang(name), "nb", "{name}");
    }
    // A Nynorsk translation, once there is one, is preferred over Bokmål.
    let both = ["en", "nb", "nn"];
    assert_eq!(pick(&[("LANG", "nn_NO")], &both), "nn");
    assert_eq!(pick(&[("LANG", "no_NO")], &both), "nb");
}

#[test]
fn portuguese() {
    assert_eq!(lang("pt_BR"), "pt-BR");
    assert_eq!(lang("pt_BR.UTF-8"), "pt-BR");
    assert_eq!(lang("pt_PT"), "pt");
    assert_eq!(lang("pt"), "pt");
    // Without pt-BR a Brazilian still reads Portuguese.
    assert_eq!(pick(&[("LANG", "pt_BR")], &["en", "pt"]), "pt");
}

#[test]
fn english_variants() {
    for british in ["en_GB", "en_AU", "en_NZ", "en_IE", "en_GB.UTF-8", "en-GB"] {
        assert_eq!(lang(british), "en-GB", "{british}");
    }
    for plain in ["en", "en_US", "en_US.UTF-8", "en_CA"] {
        assert_eq!(lang(plain), "en", "{plain}");
    }
    // An English first entry keeps later languages out.
    let env = [("LANG", "en_US.UTF-8"), ("LANGUAGE", "en_US:de")];
    assert_eq!(pick(&env, SHIPPED), "en");
}

#[test]
fn generic_language_fallback() {
    assert_eq!(lang("de_AT.UTF-8"), "de");
    assert_eq!(lang("es_MX"), "es");
    assert_eq!(lang("ru_UA"), "ru");
    assert_eq!(lang("ca_ES@valencia"), "en"); // not in SHIPPED
    assert_eq!(pick(&[("LANG", "ca_ES@valencia")], &["en", "ca"]), "ca");
}

#[test]
fn old_language_codes() {
    assert_eq!(lang("iw_IL"), "he");
    assert_eq!(pick(&[("LANG", "in_ID")], &["en", "id"]), "id");
}

#[test]
fn matching_ignores_case_and_returns_the_file_name() {
    assert_eq!(lang("PT_br"), "pt-BR");
    assert_eq!(lang("ZH_tw"), "zh-TW");
}

#[test]
fn right_to_left_languages() {
    for locale in ["ar", "he", "fa", "ar-EG", "fa-IR"] {
        assert!(is_rtl(locale), "{locale}");
    }
    for locale in ["en", "de", "ja", "zh-CN", "sr-Latn", "hi"] {
        assert!(!is_rtl(locale), "{locale}");
    }
}
