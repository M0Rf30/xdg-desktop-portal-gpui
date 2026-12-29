//! Shortcut triggers in the two notations this backend meets.
//!
//! Applications speak the XDG shortcuts spec: `+`-separated modifiers (`CTRL`, `ALT`,
//! `SHIFT`, `NUM`, `LOGO`) and an XKB keysym name last, like `CTRL+SHIFT+a` or `LOGO+x`.
//! niri's config wants `Ctrl+Shift+A` and `Super+X`, sway's `bindsym` `Ctrl+Shift+a` and
//! `Mod4+x`, Hyprland's `bind` `SUPER SHIFT, A`. One [`Trigger`] holds the modifiers and the
//! key and prints each way; [`Trigger::parse`] reads the `+` spellings too, and also what
//! other backends accept (`Ctrl+Alt+T`, `Meta+t`, `Mod+Return`, `Mod4+Return`).
//!
//! `NUM` names Num Lock, which niri ignores when it matches a bind, so it is read and
//! dropped.

use gpui::Keystroke;
use gpui_platform_linux::KeyPress;
use xkbcommon::xkb;

/// What must be held with the key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

/// A key and the modifiers held with it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Trigger {
    pub modifiers: Modifiers,
    /// The keysym name in its canonical spelling: `a`, `Return`, `F5`, `Page_Up`.
    key: String,
}

/// Keysym names whose canonical spelling is not all lowercase, for matching a name written in
/// another case (`return`, `RETURN`) and for the names gpui reports in lowercase.
const NAMED: &[&str] = &[
    "Return",
    "Escape",
    "Tab",
    "BackSpace",
    "Delete",
    "Insert",
    "Home",
    "End",
    "Page_Up",
    "Page_Down",
    "Left",
    "Right",
    "Up",
    "Down",
    "Print",
    "Pause",
    "Scroll_Lock",
    "Menu",
    "Caps_Lock",
    "Num_Lock",
    "KP_Enter",
    "KP_Add",
    "KP_Subtract",
    "KP_Multiply",
    "KP_Divide",
    "KP_Decimal",
    "KP_0",
    "KP_1",
    "KP_2",
    "KP_3",
    "KP_4",
    "KP_5",
    "KP_6",
    "KP_7",
    "KP_8",
    "KP_9",
    "XF86AudioLowerVolume",
    "XF86AudioRaiseVolume",
    "XF86AudioMute",
    "XF86AudioMicMute",
    "XF86AudioPlay",
    "XF86AudioPause",
    "XF86AudioStop",
    "XF86AudioPrev",
    "XF86AudioNext",
    "XF86MonBrightnessUp",
    "XF86MonBrightnessDown",
    "XF86Back",
    "XF86Forward",
    "XF86Search",
    "XF86HomePage",
    "XF86Mail",
    "XF86Calculator",
    "XF86Explorer",
    "XF86Favorites",
    "XF86Refresh",
    "XF86Sleep",
    "XF86WWW",
];

/// Other names for the same key.
const ALIASES: &[(&str, &str)] = &[
    ("enter", "Return"),
    ("esc", "Escape"),
    ("prior", "Page_Up"),
    ("pageup", "Page_Up"),
    ("next", "Page_Down"),
    ("pagedown", "Page_Down"),
    ("kp_page_up", "KP_Prior"),
    ("kp_page_down", "KP_Next"),
    ("back", "XF86Back"),
    ("forward", "XF86Forward"),
    ("sysrq", "Print"),
    // What Shift+Tab types on the same key.
    ("iso_left_tab", "Tab"),
];

/// Punctuation as its keysym name; gpui reports the character itself.
const PUNCTUATION: &[(char, &str)] = &[
    (',', "comma"),
    ('.', "period"),
    ('/', "slash"),
    (';', "semicolon"),
    ('\'', "apostrophe"),
    ('[', "bracketleft"),
    (']', "bracketright"),
    ('\\', "backslash"),
    ('`', "grave"),
    ('-', "minus"),
    ('=', "equal"),
    ('<', "less"),
    ('>', "greater"),
    ('?', "question"),
    (':', "colon"),
    ('"', "quotedbl"),
    ('{', "braceleft"),
    ('}', "braceright"),
    ('|', "bar"),
    ('~', "asciitilde"),
    ('!', "exclam"),
    ('@', "at"),
    ('#', "numbersign"),
    ('$', "dollar"),
    ('%', "percent"),
    ('^', "asciicircum"),
    ('&', "ampersand"),
    ('*', "asterisk"),
    ('(', "parenleft"),
    (')', "parenright"),
    ('_', "underscore"),
    ('+', "plus"),
    (' ', "space"),
];

/// Names that are modifiers, not keys.
const MODIFIER_KEYS: &[&str] = &[
    "ctrl", "control", "alt", "shift", "logo", "super", "win", "mod", "mod1", "mod4", "meta",
    "num", "platform", "function",
];

/// The spelling of `name` that both XDG and niri use.
pub(super) fn canonical_key(name: &str) -> String {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphanumeric() {
            return c.to_ascii_lowercase().to_string();
        }
        if let Some((_, named)) = PUNCTUATION.iter().find(|(p, _)| *p == c) {
            return (*named).to_owned();
        }
        return name.to_owned();
    }
    let lower = name.to_ascii_lowercase();
    if let Some((_, canonical)) = ALIASES.iter().find(|(alias, _)| *alias == lower) {
        return (*canonical).to_owned();
    }
    if let Some(number) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
        && (1..=35).contains(&number)
    {
        return format!("F{number}");
    }
    if let Some(canonical) = NAMED.iter().find(|n| n.to_ascii_lowercase() == lower) {
        return (*canonical).to_owned();
    }
    if lower == "space" {
        return "space".to_owned();
    }
    name.to_owned()
}

/// `key`, canonical, when every compositor can take it as the key of a bind: one printable
/// character (spelled `U00E9` in the binds, see [`Trigger::xkb_key`]) or an xkb keysym name
/// (ASCII letters, digits and `_`, one xkbcommon knows, in any case). The key is written into
/// `bindsym` commands, `bind` lines and the KDL file of binds, unquoted, so nothing else may
/// pass: not the separators and quotes of any of those languages, nor controls and
/// whitespace.
fn valid_key(key: String) -> Option<String> {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let printable = !c.is_control() && !c.is_whitespace();
        return (c.is_ascii_alphanumeric() || (!c.is_ascii() && printable)).then_some(key);
    }
    let plain = |name: &str| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !plain(&key) {
        return None;
    }
    // Pressing a modifier alone never completes a bind, so such a key could never fire.
    let usable = |sym: xkb::Keysym| {
        let raw = sym.raw();
        raw != 0
            && !(0xffe1..=0xffee).contains(&raw)
            && !(0xfe01..=0xfe13).contains(&raw)
            && raw != 0xff7e
    };
    let sym = xkb::keysym_from_name(&key, xkb::KEYSYM_NO_FLAGS);
    if sym.raw() != 0 {
        return usable(sym).then_some(key);
    }
    let sym = xkb::keysym_from_name(&key, xkb::KEYSYM_CASE_INSENSITIVE);
    usable(sym)
        .then(|| xkb::keysym_get_name(sym))
        .filter(|name| plain(name))
}

/// The locale key (under `global_shortcuts.keys`) of a canonical key name whose label is
/// written differently on keyboards in other languages (Invio, Canc, Pag su in Italian).
fn key_label(key: &str) -> Option<&'static str> {
    Some(match key {
        "Return" => "return",
        "BackSpace" => "backspace",
        "Delete" => "delete",
        "Escape" => "escape",
        "Tab" => "tab",
        "space" => "space",
        "Up" => "up",
        "Down" => "down",
        "Left" => "left",
        "Right" => "right",
        "Home" => "home",
        "End" => "end",
        "Page_Up" => "page_up",
        "Page_Down" => "page_down",
        "Insert" => "insert",
        "Print" => "print",
        _ => return None,
    })
}

/// gpui's guess of a US key without Shift: it guesses the shifted symbol while Shift is held.
fn unshifted(key: &str) -> &str {
    match key {
        ":" => ";",
        "\"" => "'",
        "~" => "`",
        "|" => "\\",
        "<" => ",",
        ">" => ".",
        "?" => "/",
        "{" => "[",
        "}" => "]",
        _ => key,
    }
}

fn modifier(name: &str, into: &mut Modifiers) -> bool {
    match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => into.ctrl = true,
        "alt" | "mod1" => into.alt = true,
        "shift" => into.shift = true,
        "logo" | "super" | "win" | "mod" | "mod4" | "meta" => into.logo = true,
        "num" => {}
        _ => return false,
    }
    true
}

impl Trigger {
    /// Reads a trigger written for the XDG spec or for niri; `None` when it does not name a
    /// key, a modifier is unknown, or the key is not a keysym name or a letter (applications
    /// choose this text, and it ends up in the compositors' command and config languages).
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
        let key = parts.pop().filter(|k| !k.is_empty())?;
        if MODIFIER_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
            return None;
        }
        let mut modifiers = Modifiers::default();
        if !parts.into_iter().all(|m| modifier(m, &mut modifiers)) {
            return None;
        }
        Self::of(modifiers, key)
    }

    /// The trigger of `key`, in any spelling [`canonical_key`] reads, when a bind can carry it.
    fn of(modifiers: Modifiers, key: &str) -> Option<Self> {
        Some(Self {
            modifiers,
            key: valid_key(canonical_key(key))?,
        })
    }

    /// The trigger of a key pressed in a capture field. A compositor matches a bind against the
    /// key as the layout names it without modifiers, plus the modifiers held, so that comes
    /// from `press`; `keystroke` alone would bind `CTRL+exclam` for Ctrl+Shift+1. Without a
    /// `press` (simulated keystrokes) it is all there is.
    pub fn from_press(press: Option<KeyPress>, keystroke: &Keystroke) -> Option<Self> {
        let Some(press) = press.filter(|p| p.keysym != 0) else {
            return Self::from_keystroke(keystroke);
        };
        let sym = xkb::Keysym::new(press.keysym);
        // Compositors match the key of a non-Latin layout by what it types on a Latin one,
        // which is gpui's one-character guess of the US key.
        let foreign = char::from_u32(xkb::keysym_to_utf32(sym)).is_some_and(|c| c >= '\u{250}');
        let key = if foreign && keystroke.key.len() == 1 {
            unshifted(&keystroke.key).to_owned()
        } else {
            xkb::keysym_get_name(sym)
        };
        let m = &keystroke.modifiers;
        let modifiers = Modifiers {
            ctrl: m.control,
            alt: m.alt,
            shift: press.shift,
            logo: m.platform,
        };
        Self::of(modifiers, &key)
    }

    /// The trigger of a key press as gpui reports it; `None` for a modifier pressed alone and
    /// for a key that has no name a bind could carry.
    pub fn from_keystroke(keystroke: &Keystroke) -> Option<Self> {
        if MODIFIER_KEYS.contains(&keystroke.key.as_str()) || keystroke.key.is_empty() {
            return None;
        }
        let m = &keystroke.modifiers;
        let modifiers = Modifiers {
            ctrl: m.control,
            alt: m.alt,
            shift: m.shift,
            logo: m.platform,
        };
        Self::of(modifiers, &keystroke.key)
    }

    /// Whether the trigger can be grabbed without breaking typing: a letter, digit or
    /// editing key needs Ctrl, Alt or Super with it, while function and media keys do not.
    pub fn can_stand_alone(&self) -> bool {
        let m = self.modifiers;
        if m.ctrl || m.alt || m.logo {
            return true;
        }
        let key = self.key.as_str();
        key.starts_with("XF86")
            || matches!(key, "Print" | "Pause" | "Scroll_Lock" | "Menu")
            || key
                .strip_prefix('F')
                .is_some_and(|n| n.parse::<u8>().is_ok())
    }

    fn modifier_names(&self, names: [&'static str; 4]) -> impl Iterator<Item = &'static str> {
        let m = self.modifiers;
        [m.ctrl, m.alt, m.shift, m.logo]
            .into_iter()
            .zip(names)
            .filter_map(|(held, name)| held.then_some(name))
    }

    /// The XDG spelling: `CTRL+SHIFT+a`, `LOGO+Return`.
    pub fn xdg(&self) -> String {
        let mut out = String::new();
        for name in self.modifier_names(["CTRL", "ALT", "SHIFT", "LOGO"]) {
            out.push_str(name);
            out.push('+');
        }
        out.push_str(&self.key);
        out
    }

    /// What the dialogs and `trigger_description` show, in the UI language: `Ctrl+Shift+A`,
    /// or `Ctrl+Maiusc+A` in Italian.
    pub fn label(&self) -> String {
        self.label_in(&rust_i18n::locale())
    }

    fn label_in(&self, locale: &str) -> String {
        let mut out = String::new();
        for name in self.modifier_names(["ctrl", "alt", "shift", "super"]) {
            let key = format!("global_shortcuts.keys.{name}");
            out.push_str(&rust_i18n::t!(&key, locale = locale));
            out.push('+');
        }
        match key_label(&self.key) {
            Some(name) => {
                let key = format!("global_shortcuts.keys.{name}");
                out.push_str(&rust_i18n::t!(&key, locale = locale));
            }
            None if self.key.len() == 1 => out.push_str(&self.key.to_ascii_uppercase()),
            None => out.push_str(&self.key),
        }
        out
    }

    /// The key as xkbcommon reads it: the keysym name, or `U00E9` for a character that has
    /// no name of its own here.
    fn xkb_key(&self) -> String {
        let mut chars = self.key.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_ascii() => format!("U{:04X}", c as u32),
            _ => self.key.clone(),
        }
    }

    /// The sway spelling for `bindsym`: `Ctrl+Shift+a`, `Mod4+Return`, `Mod1+comma`.
    pub fn sway(&self) -> String {
        let mut out = String::new();
        for name in self.modifier_names(["Ctrl", "Mod1", "Shift", "Mod4"]) {
            out.push_str(name);
            out.push('+');
        }
        out.push_str(&self.xkb_key());
        out
    }

    /// The Hyprland spelling for `bind`: the modifiers (`SUPER SHIFT`, empty for none) and
    /// the key (`A`, `Return`, `comma`).
    pub fn hyprland(&self) -> (String, String) {
        let m = self.modifiers;
        let mods = [
            (m.logo, "SUPER"),
            (m.ctrl, "CTRL"),
            (m.alt, "ALT"),
            (m.shift, "SHIFT"),
        ]
        .into_iter()
        .filter_map(|(held, name)| held.then_some(name))
        .collect::<Vec<_>>()
        .join(" ");
        let key = self.xkb_key();
        let key = if key.len() == 1 {
            key.to_ascii_uppercase()
        } else {
            key
        };
        (mods, key)
    }

    /// The niri spelling, which the bind file uses: `Ctrl+Shift+A`, `Super+Return`.
    pub fn niri(&self) -> String {
        let mut out = String::new();
        for name in self.modifier_names(["Ctrl", "Alt", "Shift", "Super"]) {
            out.push_str(name);
            out.push('+');
        }
        let key = self.xkb_key();
        if key.len() == 1 {
            out.push_str(&key.to_ascii_uppercase());
        } else {
            out.push_str(&key);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Trigger {
        Trigger::parse(text).unwrap_or_else(|| panic!("{text} should parse"))
    }

    #[test]
    fn xdg_triggers_become_niri_binds() {
        assert_eq!(parse("CTRL+SHIFT+a").niri(), "Ctrl+Shift+A");
        assert_eq!(parse("LOGO+x").niri(), "Super+X");
        assert_eq!(parse("CTRL+ALT+Delete").niri(), "Ctrl+Alt+Delete");
        assert_eq!(parse("LOGO+Return").niri(), "Super+Return");
        assert_eq!(parse("F5").niri(), "F5");
    }

    #[test]
    fn xdg_triggers_become_sway_binds() {
        assert_eq!(parse("CTRL+SHIFT+a").sway(), "Ctrl+Shift+a");
        assert_eq!(parse("CTRL+ALT+t").sway(), "Ctrl+Mod1+t");
        assert_eq!(parse("LOGO+Return").sway(), "Mod4+Return");
        assert_eq!(
            parse("LOGO+SHIFT+ALT+CTRL+x").sway(),
            "Ctrl+Mod1+Shift+Mod4+x"
        );
        assert_eq!(parse("F13").sway(), "F13");
        assert_eq!(parse("LOGO+F5").sway(), "Mod4+F5");
        assert_eq!(parse("LOGO+KP_Enter").sway(), "Mod4+KP_Enter");
        assert_eq!(parse("CTRL+KP_5").sway(), "Ctrl+KP_5");
        assert_eq!(parse("NUM+KP_1").sway(), "KP_1");
        assert_eq!(parse("XF86AudioMute").sway(), "XF86AudioMute");
        assert_eq!(parse("LOGO+Page_Down").sway(), "Mod4+Page_Down");
    }

    #[test]
    fn modifier_keys_cannot_be_the_key_of_a_bind() {
        assert_eq!(Trigger::parse("LOGO+Super_L"), None);
        assert_eq!(Trigger::parse("CTRL+shift_r"), None);
        assert!(Trigger::parse("LOGO+XF86Launch1").is_some());
    }

    #[test]
    fn punctuation_is_spelled_as_keysym_names_for_sway() {
        // A literal `+` or `,` would end the combination or the command.
        assert_eq!(parse("LOGO+,").sway(), "Mod4+comma");
        assert_eq!(parse("LOGO+;").sway(), "Mod4+semicolon");
        assert_eq!(parse("LOGO+-").sway(), "Mod4+minus");
        assert_eq!(parse("LOGO+space").sway(), "Mod4+space");
        assert_eq!(parse("CTRL+plus").sway(), "Ctrl+plus");
        assert_eq!(parse("LOGO+\\").sway(), "Mod4+backslash");
    }

    #[test]
    fn characters_without_a_name_use_their_unicode_keysym() {
        assert_eq!(parse("LOGO+é").sway(), "Mod4+U00E9");
        assert_eq!(parse("LOGO+é").hyprland(), ("SUPER".into(), "U00E9".into()));
        assert_eq!(parse("LOGO+€").sway(), "Mod4+U20AC");
    }

    #[test]
    fn sway_binds_round_trip() {
        for xdg in [
            "CTRL+ALT+SHIFT+LOGO+z",
            "CTRL+Page_Up",
            "LOGO+comma",
            "LOGO+KP_Add",
            "SHIFT+F24",
            "XF86AudioPlay",
            "ALT+Tab",
        ] {
            assert_eq!(parse(&parse(xdg).sway()), parse(xdg), "{xdg}");
        }
        assert_eq!(parse("Mod1+Mod4+Return"), parse("ALT+LOGO+Return"));
    }

    #[test]
    fn xdg_triggers_become_hyprland_binds() {
        let hypr = |text: &str| parse(text).hyprland();
        assert_eq!(hypr("CTRL+SHIFT+a"), ("CTRL SHIFT".into(), "A".into()));
        assert_eq!(hypr("LOGO+SHIFT+a"), ("SUPER SHIFT".into(), "A".into()));
        assert_eq!(hypr("LOGO+Return"), ("SUPER".into(), "Return".into()));
        assert_eq!(
            hypr("CTRL+ALT+SHIFT+LOGO+5"),
            ("SUPER CTRL ALT SHIFT".into(), "5".into())
        );
        assert_eq!(hypr("F5"), ("".into(), "F5".into()));
        assert_eq!(hypr("XF86AudioMute"), ("".into(), "XF86AudioMute".into()));
        assert_eq!(hypr("LOGO+KP_Enter"), ("SUPER".into(), "KP_Enter".into()));
        assert_eq!(hypr("CTRL+KP_0"), ("CTRL".into(), "KP_0".into()));
        assert_eq!(hypr("LOGO+,"), ("SUPER".into(), "comma".into()));
        assert_eq!(hypr("LOGO+."), ("SUPER".into(), "period".into()));
        assert_eq!(hypr("LOGO+;"), ("SUPER".into(), "semicolon".into()));
        assert_eq!(hypr("ALT+space"), ("ALT".into(), "space".into()));
    }

    #[test]
    fn labels_use_the_keyboard_names_of_the_language() {
        assert_eq!(parse("CTRL+SHIFT+a").label_in("en"), "Ctrl+Shift+A");
        assert_eq!(parse("CTRL+SHIFT+a").label_in("it"), "Ctrl+Maiusc+A");
        assert_eq!(parse("LOGO+Return").label_in("it"), "Super+Invio");
        assert_eq!(parse("ALT+Page_Down").label_in("en"), "Alt+Page Down");
        assert_eq!(parse("F5").label_in("it"), "F5");
        // Keys without a translated name keep their keysym name.
        assert_eq!(parse("XF86AudioPlay").label_in("it"), "XF86AudioPlay");
    }

    #[test]
    fn niri_binds_become_xdg_triggers() {
        assert_eq!(parse("Ctrl+Shift+A").xdg(), "CTRL+SHIFT+a");
        assert_eq!(parse("Super+X").xdg(), "LOGO+x");
        assert_eq!(parse("Mod+Return").xdg(), "LOGO+Return");
        assert_eq!(parse("Win+Alt+L").xdg(), "ALT+LOGO+l");
        assert_eq!(parse("ctrl+alt+t").xdg(), "CTRL+ALT+t");
    }

    #[test]
    fn both_spellings_round_trip() {
        for xdg in [
            "CTRL+ALT+SHIFT+LOGO+z",
            "CTRL+Page_Up",
            "LOGO+comma",
            "XF86AudioPlay",
        ] {
            assert_eq!(parse(xdg).xdg(), xdg);
            assert_eq!(parse(&parse(xdg).niri()), parse(xdg));
        }
    }

    #[test]
    fn key_names_are_normalized() {
        assert_eq!(parse("CTRL+enter").xdg(), "CTRL+Return");
        assert_eq!(parse("CTRL+RETURN").xdg(), "CTRL+Return");
        assert_eq!(parse("CTRL+pageup").xdg(), "CTRL+Page_Up");
        assert_eq!(parse("CTRL+Prior").xdg(), "CTRL+Page_Up");
        assert_eq!(parse("CTRL+f12").xdg(), "CTRL+F12");
        assert_eq!(parse("CTRL+SPACE").xdg(), "CTRL+space");
        assert_eq!(parse("LOGO+-").xdg(), "LOGO+minus");
        assert_eq!(parse("LOGO+Cyrillic_ya").xdg(), "LOGO+Cyrillic_ya");
    }

    #[test]
    fn num_lock_is_dropped() {
        assert_eq!(parse("NUM+KP_1").xdg(), "KP_1");
        assert_eq!(parse("CTRL+NUM+KP_1").niri(), "Ctrl+KP_1");
    }

    #[test]
    fn malformed_triggers_are_refused() {
        for bad in ["", "CTRL+", "+a", "HYPER+a", "CTRL+SHIFT", "Alt", "CTRL++a"] {
            assert_eq!(Trigger::parse(bad), None, "{bad:?}");
        }
    }

    /// Keys the applications choose reach `bindsym` commands, Hyprland's `bind` lines and the
    /// unquoted node names of niri's KDL, so only key names may pass.
    #[test]
    fn keys_that_are_not_key_names_are_refused() {
        let hostile = [
            "a, exec, evil",
            "a; exec touch /tmp/x",
            "a\" exec touch /tmp/x",
            "a' ; exec evil",
            "CTRL+a\nbind = , a, exec, evil",
            "CTRL+a\rexec evil",
            "CTRL+a }\n    bind { spawn \"evil\" }",
            "CTRL+a { spawn \"evil\"; }",
            "CTRL+{a}",
            "CTRL+a b",
            "CTRL+a\tb",
            "CTRL+$(evil)",
            "CTRL+`evil`",
            "CTRL+[con_id=1] kill",
            "CTRL+a\\",
            "CTRL+/- a",
            "CTRL+a=b",
            "CTRL+\u{0}",
            "CTRL+\u{7f}",
            "CTRL+\u{2028}",
            "CTRL+\u{85}",
            "CTRL+\u{a0}",
            "CTRL+NoSuchKeysym",
            "CTRL+XF86NoSuchKey",
            "CTRL+\u{e9}\u{e9}",
        ];
        for text in hostile {
            assert_eq!(Trigger::parse(text), None, "{text:?}");
        }
        for key in ["a, exec, evil", "a;b", "a\"b", "a\nb", "a}b", "\u{0}"] {
            let stroke = Keystroke {
                key: key.into(),
                ..Keystroke::default()
            };
            assert_eq!(Trigger::from_keystroke(&stroke), None, "{key:?}");
        }
    }

    #[test]
    fn real_key_names_are_still_taken_and_print_safely_for_every_compositor() {
        let keys = [
            "a",
            "Z",
            "5",
            "F5",
            "F24",
            "Return",
            "enter",
            "space",
            "comma",
            "period",
            "semicolon",
            "plus",
            "minus",
            "apostrophe",
            "quotedbl",
            "braceleft",
            "bar",
            "backslash",
            "Page_Up",
            "Prior",
            "KP_5",
            "KP_Enter",
            "Cyrillic_ya",
            "XF86AudioPlay",
            "XF86MonBrightnessUp",
            "U00E9",
            "udiaeresis",
            "\u{e9}",
            "\u{44f}",
            "\u{65e5}",
            "\u{20ac}",
            "RETURN",
            "cyrillic_YA",
            ",",
            ";",
            "'",
            "\"",
            "{",
            "}",
            "|",
            "\\",
            "$",
            "`",
        ];
        let safe = |text: &str| {
            text.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '+' | ' '))
        };
        for key in keys {
            let trigger = Trigger::parse(&format!("CTRL+ALT+{key}"))
                .unwrap_or_else(|| panic!("{key:?} should be a key"));
            let (mods, hypr_key) = trigger.hyprland();
            for text in [trigger.sway(), trigger.niri(), mods, hypr_key] {
                assert!(safe(&text), "{key:?} became {text:?}");
            }
            assert_eq!(Trigger::parse(&trigger.xdg()), Some(trigger));
        }
    }

    #[test]
    fn keystrokes_become_triggers() {
        let stroke = |text: &'static str| Keystroke::parse(text).expect("a keystroke");
        assert_eq!(
            Trigger::from_keystroke(&stroke("ctrl-shift-a")).map(|t| t.xdg()),
            Some("CTRL+SHIFT+a".into())
        );
        assert_eq!(
            Trigger::from_keystroke(&stroke("super-enter")).map(|t| t.xdg()),
            Some("LOGO+Return".into())
        );
        assert_eq!(
            Trigger::from_keystroke(&stroke("alt-pageup")).map(|t| t.xdg()),
            Some("ALT+Page_Up".into())
        );
        assert_eq!(
            Trigger::from_keystroke(&stroke("ctrl-,")).map(|t| t.xdg()),
            Some("CTRL+comma".into())
        );
        let lone_modifier = Keystroke {
            key: "shift".into(),
            ..Keystroke::default()
        };
        assert_eq!(Trigger::from_keystroke(&lone_modifier), None);
    }

    #[test]
    fn a_press_binds_the_key_itself_not_what_it_typed() {
        let bound = |name: &str, shift: bool, typed: &str| {
            let press = KeyPress {
                keysym: xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS).raw(),
                shift,
            };
            let keystroke = Keystroke {
                modifiers: gpui::Modifiers {
                    control: true,
                    ..Default::default()
                },
                key: typed.into(),
                key_char: None,
            };
            Trigger::from_press(Some(press), &keystroke).map(|t| t.xdg())
        };
        let cases = [
            // gpui drops Shift for symbols.
            ("1", true, "!", "CTRL+SHIFT+1"),
            ("slash", true, "?", "CTRL+SHIFT+slash"),
            // It strips `KP_` and guesses US positions.
            ("KP_End", false, "1", "CTRL+KP_End"),
            ("udiaeresis", false, "[", "CTRL+udiaeresis"),
            // A non-Latin layout binds the Latin key at that position.
            ("Cyrillic_ya", false, "z", "CTRL+z"),
            ("Cyrillic_zhe", true, ":", "CTRL+SHIFT+semicolon"),
            // The names these keys had before.
            ("ISO_Left_Tab", true, "tab", "CTRL+SHIFT+Tab"),
            ("Prior", false, "pageup", "CTRL+Page_Up"),
            ("Next", false, "pagedown", "CTRL+Page_Down"),
        ];
        for (name, shift, typed, expected) in cases {
            assert_eq!(
                bound(name, shift, typed).as_deref(),
                Some(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn plain_typing_keys_cannot_be_grabbed() {
        assert!(!parse("a").can_stand_alone());
        assert!(!parse("SHIFT+a").can_stand_alone());
        assert!(!parse("Return").can_stand_alone());
        assert!(parse("CTRL+a").can_stand_alone());
        assert!(parse("LOGO+Return").can_stand_alone());
        assert!(parse("F9").can_stand_alone());
        assert!(parse("XF86AudioPlay").can_stand_alone());
        assert!(parse("Print").can_stand_alone());
    }
}
