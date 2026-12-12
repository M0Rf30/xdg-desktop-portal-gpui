//! `org.freedesktop.impl.portal.Email`: composes a message in the user's mail client.
//!
//! There is no dialog: the request becomes a `mailto:` URI (RFC 6068) that the default
//! `x-scheme-handler/mailto` application opens as a draft the user finishes and sends.
//! Attachments ride along as `attach=` parameters; Thunderbird only honours those on its
//! `-compose` command line, so it is started that way. With no mail client the request
//! fails (response 2), which tells the app to fall back to something of its own.

use std::{
    collections::HashMap,
    io,
    path::Path,
    process::{Command, Stdio},
};

use freedesktop_desktop_entry::get_languages_from_env;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use zbus::{Connection, OwnedObjectPath, OwnedVariant};

use super::file_chooser::paths::uri as file_uri;
use crate::{
    bridge::{Ui, unblock},
    desktop,
    request::{self, Results},
};

const MAILTO: &str = "x-scheme-handler/mailto";

pub struct Portal;

impl Portal {
    pub fn new(_ui: Ui) -> Self {
        Self
    }
}

/// Everything but the RFC 3986 unreserved characters.
const ENCODE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The same for an address, which may keep its `@` and the sub-delimiters mail addresses use.
const ENCODE_ADDRESS: &AsciiSet = &ENCODE
    .remove(b'@')
    .remove(b'!')
    .remove(b'$')
    .remove(b'\'')
    .remove(b'*')
    .remove(b'+');

fn encode(text: &str) -> String {
    utf8_percent_encode(text, ENCODE).to_string()
}

fn encode_address(text: &str) -> String {
    utf8_percent_encode(text, ENCODE_ADDRESS).to_string()
}

/// A message to draft.
#[derive(Debug, Default, PartialEq)]
struct Message {
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    subject: Option<String>,
    body: Option<String>,
    /// `file://` URIs.
    attachments: Vec<String>,
}

fn strings(options: &HashMap<String, OwnedVariant>, key: &str) -> Vec<String> {
    options
        .get(key)
        .and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

fn string(options: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .filter(|s| !s.is_empty())
}

/// An attachment as the frontend sends it (an absolute path) or already as a URI.
fn attachment_uri(attachment: &str) -> String {
    if attachment.contains("://") {
        attachment.to_string()
    } else {
        file_uri(Path::new(attachment))
    }
}

impl Message {
    fn from_options(options: &HashMap<String, OwnedVariant>) -> Self {
        let mut to = Vec::new();
        to.extend(string(options, "address"));
        for address in strings(options, "addresses") {
            if !to.contains(&address) {
                to.push(address);
            }
        }
        Self {
            to,
            cc: strings(options, "cc"),
            bcc: strings(options, "bcc"),
            subject: string(options, "subject"),
            body: string(options, "body"),
            attachments: strings(options, "attachments")
                .iter()
                .map(|a| attachment_uri(a))
                .collect(),
        }
    }

    /// The `mailto:` URI of the message. Line breaks in the body become CRLF, as the RFC
    /// asks.
    fn mailto(&self) -> String {
        let mut uri = String::from("mailto:");
        let to: Vec<String> = self.to.iter().map(|a| encode_address(a)).collect();
        uri.push_str(&to.join(","));

        let mut fields: Vec<String> = Vec::new();
        let list = |name: &str, addresses: &[String]| {
            (!addresses.is_empty()).then(|| {
                let addresses: Vec<String> = addresses.iter().map(|a| encode_address(a)).collect();
                format!("{name}={}", addresses.join(","))
            })
        };
        fields.extend(list("cc", &self.cc));
        fields.extend(list("bcc", &self.bcc));
        if let Some(subject) = &self.subject {
            fields.push(format!("subject={}", encode(subject)));
        }
        if let Some(body) = &self.body {
            let crlf = body.replace("\r\n", "\n").replace('\n', "\r\n");
            fields.push(format!("body={}", encode(&crlf)));
        }
        fields.extend(
            self.attachments
                .iter()
                .map(|a| format!("attach={}", encode(a))),
        );
        if !fields.is_empty() {
            uri.push('?');
            uri.push_str(&fields.join("&"));
        }
        uri
    }
}

/// Whether `id` is Thunderbird or a fork that takes the same command line.
fn is_thunderbird(id: &str) -> bool {
    let id = id.to_lowercase();
    id.contains("thunderbird") || id.contains("betterbird")
}

/// Starts the mail client `id` on the draft `mailto`.
fn open(id: &str, message: &Message, activation_token: Option<&str>) -> io::Result<()> {
    let mailto = message.mailto();
    if message.attachments.is_empty() || !is_thunderbird(id) {
        return desktop::launch(id, &[&mailto], activation_token);
    }
    let entry = desktop::entry(id).ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, format!("no desktop file for {id}"))
    })?;
    let mut args = entry
        .parse_exec_with_uris::<String>(&[], &get_languages_from_env())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    args.extend(["-compose".to_string(), mailto]);
    let mut command = Command::new("systemd-run");
    command
        .args(["--user", "--scope", "--quiet", "--collect", "--"])
        .args(&args);
    if let Some(token) = activation_token {
        command.env("XDG_ACTIVATION_TOKEN", token);
        command.env("DESKTOP_STARTUP_ID", token);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Email")]
impl Portal {
    #[zbus(out_args("response", "results"))]
    async fn compose_email(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        _parent_window: String,
        options: HashMap<String, OwnedVariant>,
    ) -> (u32, Results) {
        let message = Message::from_options(&options);
        let activation_token = string(&options, "activation_token");
        let work = async move {
            let launched = unblock(move || {
                let client = desktop::default_for(MAILTO).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "no default mail client")
                })?;
                open(&client, &message, activation_token.as_deref())
            })
            .await;
            match launched {
                Ok(()) => (request::SUCCESS, Results::new()),
                Err(e) => {
                    log::warn!("cannot compose an email for {app_id:?}: {e}");
                    request::failed()
                }
            }
        };
        request::run(connection, handle, work).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_message() {
        let message = Message {
            to: vec!["a@example.org".into(), "b+tag@example.org".into()],
            cc: vec!["c@example.org".into()],
            bcc: vec!["d@example.org".into()],
            subject: Some("Hello & welcome, 100% sure?".into()),
            body: Some("one\ntwo\r\nthree".into()),
            attachments: vec!["file:///tmp/a%20b.txt".into()],
        };
        assert_eq!(
            message.mailto(),
            "mailto:a@example.org,b+tag@example.org\
             ?cc=c@example.org&bcc=d@example.org\
             &subject=Hello%20%26%20welcome%2C%20100%25%20sure%3F\
             &body=one%0D%0Atwo%0D%0Athree\
             &attach=file%3A%2F%2F%2Ftmp%2Fa%2520b.txt"
        );
    }

    #[test]
    fn empty_message_is_a_bare_mailto() {
        assert_eq!(Message::default().mailto(), "mailto:");
    }

    #[test]
    fn no_recipient_still_carries_fields() {
        let message = Message {
            subject: Some("Hi".into()),
            ..Default::default()
        };
        assert_eq!(message.mailto(), "mailto:?subject=Hi");
    }

    #[test]
    fn paths_become_file_uris() {
        assert_eq!(attachment_uri("/tmp/a b.txt"), "file:///tmp/a%20b.txt");
        assert_eq!(attachment_uri("file:///tmp/x"), "file:///tmp/x");
    }

    #[test]
    fn thunderbird_forks_are_recognised() {
        assert!(is_thunderbird("net.thunderbird.Thunderbird"));
        assert!(is_thunderbird("org.mozilla.Thunderbird"));
        assert!(is_thunderbird("eu.betterbird.Betterbird"));
        assert!(!is_thunderbird("org.gnome.Evolution"));
    }
}
