//! Hyprland's IPC: `.socket.sock` takes one command per connection and answers until it
//! closes; `.socket2.sock` streams `event>>data` lines.

use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
};

use serde_json::Value;

/// The instance directory, `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE` (or the only
/// instance there when the variable was not exported).
pub fn instance() -> Option<PathBuf> {
    let hypr = super::runtime_dir().join("hypr");
    if let Some(signature) = super::var("HYPRLAND_INSTANCE_SIGNATURE") {
        let dir = hypr.join(signature);
        return dir.join(".socket.sock").exists().then_some(dir);
    }
    let mut found = std::fs::read_dir(hypr)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| dir.join(".socket.sock").exists());
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

fn socket(name: &str) -> io::Result<PathBuf> {
    instance()
        .map(|dir| dir.join(name))
        .ok_or_else(|| io::Error::other("Hyprland's IPC socket is not found"))
}

/// Sends `command` (`j/clients`, `eval hl.bind(...)`, `[[BATCH]]a;b`) and returns the answer.
/// A batch answers each command in turn, the answers separated by a blank line.
pub fn request(command: &str) -> io::Result<String> {
    let mut stream = UnixStream::connect(socket(".socket.sock")?)?;
    stream.set_read_timeout(Some(super::IPC_TIMEOUT))?;
    stream.set_write_timeout(Some(super::IPC_TIMEOUT))?;
    stream.write_all(command.as_bytes())?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

/// A `j/...` request, parsed.
pub fn request_json(command: &str) -> io::Result<Value> {
    serde_json::from_str(&request(command)?).map_err(io::Error::other)
}

/// The event stream: `(event, data)` for each `event>>data` line.
pub fn events() -> io::Result<impl Iterator<Item = io::Result<(String, String)>>> {
    let stream = UnixStream::connect(socket(".socket2.sock")?)?;
    Ok(BufReader::new(stream).lines().map(|line| {
        let line = line?;
        Ok(match line.split_once(">>") {
            Some((event, data)) => (event.to_owned(), data.to_owned()),
            None => (line, String::new()),
        })
    }))
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use super::*;
    use crate::compositor::{Compositor, current};

    /// Needs a running Hyprland whose IPC sockets are in `$XDG_RUNTIME_DIR/hypr` (a nested one
    /// is fine) and no `NIRI_SOCKET` in the environment.
    #[test]
    #[ignore = "needs a running Hyprland"]
    fn live_the_session_is_detected_and_answers_json() {
        assert_eq!(current(), Compositor::Hyprland);
        let version = request_json("j/version").unwrap();
        assert!(version["tag"].is_string(), "{version}");
        assert!(request_json("j/clients").unwrap().is_array());
        assert!(request_json("j/monitors").unwrap().is_array());
    }

    /// A `[[BATCH]]` answers each command in order, so `all_ok` can tell a refused bind from
    /// a granted one.
    #[test]
    #[ignore = "needs a running Hyprland"]
    fn live_a_batch_answers_every_command() {
        let answer = request("[[BATCH]]j/version;nosuchcommand").unwrap();
        assert!(answer.contains("\"tag\""), "{answer}");
        assert!(answer.trim_end().ends_with("unknown request"), "{answer}");
    }

    /// Reloading the configuration is announced on the event stream.
    #[test]
    #[ignore = "needs a running Hyprland whose configuration may be reloaded"]
    fn live_events_announce_a_reload() {
        let events = events().unwrap();
        let (seen, found) = mpsc::channel();
        std::thread::spawn(move || {
            for (name, _) in events.flatten() {
                if name == "configreloaded" {
                    let _ = seen.send(());
                    return;
                }
            }
        });
        request("reload").unwrap();
        found
            .recv_timeout(Duration::from_secs(5))
            .expect("configreloaded");
    }
}
