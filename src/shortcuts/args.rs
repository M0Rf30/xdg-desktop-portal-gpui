//! How application and shortcut ids travel through the command line of a runtime bind.
//!
//! sway and Hyprland take a bind as one line of their own command language, which splits on
//! `;` and `,`, honours quotes and backslashes in ways that differ between the commands and
//! the shell the bind finally runs, and expands variables. The ids come from sandboxed
//! applications and can be any string, so quoting them would depend on parser details that
//! cannot all be checked from here. Instead an id that is not plain (letters, digits, `.`,
//! `_`, `-`) is sent as `=` followed by the hex of its UTF-8 bytes, which no parser treats
//! specially, and [`decode`] turns it back when the bind calls the portal. A plain id that
//! starts with `=` or `-` is encoded too, so a decoded id is never ambiguous.
//!
//! The path of the executable cannot be encoded: [`plain_path`] accepts only a path that
//! needs no quoting in either language.

use std::path::Path;

/// Whether `arg` can stand on a command line as it is.
fn plain(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `arg` as it is put on the command line of a bind.
pub fn encode(arg: &str) -> String {
    if plain(arg) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(1 + 2 * arg.len());
    out.push('=');
    for byte in arg.bytes() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The id that [`encode`] made `arg` from. An argument that is not an encoding is returned
/// unchanged.
pub fn decode(arg: &str) -> String {
    let Some(hex) = arg.strip_prefix('=') else {
        return arg.to_owned();
    };
    if hex.len() % 2 != 0 {
        return arg.to_owned();
    }
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect();
    bytes
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_else(|| arg.to_owned())
}

/// `exe` as text that goes into a bind unquoted, or `None` when it has a character that
/// sway's or Hyprland's parser, or the shell behind them, could read as more than a path.
pub fn plain_path(exe: &Path) -> Option<&str> {
    let text = exe.to_str()?;
    (!text.is_empty()
        && !text.starts_with('-')
        && text.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+' | ':' | '@')
        }))
    .then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_ids_pass_through() {
        assert_eq!(encode("org.example.App"), "org.example.App");
        assert_eq!(encode("toggle-mute_2"), "toggle-mute_2");
    }

    #[test]
    fn everything_else_is_hex() {
        assert_eq!(encode(""), "=");
        assert_eq!(encode("a b"), "=612062");
        assert_eq!(encode("=61"), "=3d3631");
        assert_eq!(encode("-x"), "=2d78");
        assert_eq!(encode("é"), "=c3a9");
    }

    #[test]
    fn nothing_that_a_command_parser_reads_survives_encoding() {
        let hostile = [
            "a;exec rm -rf ~",
            "a, exec evil",
            "a\nexec evil",
            "a\"b'c\\d",
            "$(reboot)",
            "`reboot`",
            "[app_id=.*] kill",
            "a#b",
            "{x}",
            "%",
        ];
        for text in hostile {
            let encoded = encode(text);
            assert!(
                encoded
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '='),
                "{text:?} became {encoded:?}"
            );
            assert_eq!(decode(&encoded), text);
        }
    }

    #[test]
    fn encoding_round_trips() {
        for text in [
            "",
            "=",
            "==",
            "=zz",
            "a b",
            "org.x.Y",
            "-",
            "日本語",
            "\u{0}",
        ] {
            assert_eq!(decode(&encode(text)), text, "{text:?}");
        }
    }

    #[test]
    fn what_is_not_an_encoding_is_left_alone() {
        assert_eq!(decode("plain"), "plain");
        assert_eq!(decode("=abc"), "=abc");
        assert_eq!(decode("=zz"), "=zz");
        // Not UTF-8.
        assert_eq!(decode("=ff"), "=ff");
    }

    #[test]
    fn only_plain_executable_paths_are_accepted() {
        fn path(text: &str) -> Option<&str> {
            plain_path(Path::new(text))
        }
        assert_eq!(
            path("/usr/bin/xdg-desktop-portal-gpui"),
            Some("/usr/bin/xdg-desktop-portal-gpui")
        );
        assert_eq!(path("/home/me/.cargo/bin/x"), Some("/home/me/.cargo/bin/x"));
        assert_eq!(
            path("xdg-desktop-portal-gpui"),
            Some("xdg-desktop-portal-gpui")
        );
        for bad in [
            "",
            "/home/me/my apps/x",
            "/opt/a;b/x",
            "/opt/a,b/x",
            "/opt/a'b/x",
            "/opt/a\"b/x",
            "/opt/a\\b/x",
            "/opt/$HOME/x",
            "/opt/a\nb/x",
            "-x",
        ] {
            assert_eq!(path(bad), None, "{bad:?}");
        }
    }
}
