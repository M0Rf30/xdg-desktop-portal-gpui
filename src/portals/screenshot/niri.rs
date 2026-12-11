//! The part of niri's IPC the screenshot portal uses: which window has focus, letting the
//! user click a window, and taking a window or screen picture into a file.
//!
//! niri's screenshot actions answer `Handled` at once and encode the picture on a thread of
//! their own, so the reply says nothing about the file. The `ScreenshotCaptured` event does:
//! it carries the path niri wrote. Every capture therefore subscribes to the event stream
//! first, then sends the action on a second connection and waits for the event.
//!
//! Every screenshot action also puts the picture on the clipboard and shows niri's own
//! "Screenshot captured" notification; there is no option to turn either off. (The GNOME
//! `org.gnome.Shell.Screenshot` call does neither, which is why the screen target prefers it.)
//!
//! Requests are blocking: callers run them through [`crate::bridge::unblock`].

use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

/// How long a plain request, or a capture from request to event, may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What to photograph through niri's own screenshot actions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shot {
    /// The focused output.
    Screen { pointer: bool },
    /// One window, by niri's window id.
    Window { id: u64, pointer: bool },
}

/// niri's IPC socket.
#[derive(Clone)]
pub struct Niri {
    socket: OsString,
}

impl Niri {
    /// The socket named by `$NIRI_SOCKET`; `None` outside niri.
    pub fn from_env() -> Option<Self> {
        Some(Self {
            socket: std::env::var_os("NIRI_SOCKET").filter(|s| !s.is_empty())?,
        })
    }

    /// Whether niri answers on the socket.
    pub fn reachable(&self) -> bool {
        self.call(&json!("Version"), Some(TIMEOUT)).is_ok()
    }

    /// The id of the focused window, if any.
    pub fn focused_window(&self) -> io::Result<Option<u64>> {
        let reply = self.call(&json!("FocusedWindow"), Some(TIMEOUT))?;
        Ok(window_id(&reply, "FocusedWindow"))
    }

    /// Lets the user click a window and returns its id. `None`: the user cancelled (Escape)
    /// or clicked where there is no window. Waits as long as the user takes.
    ///
    /// niri has no way to abort a pick it is waiting on, so a pick whose request was closed
    /// ends only at the user's next click or Escape.
    pub fn pick_window(&self) -> io::Result<Option<u64>> {
        let reply = self.call(&json!("PickWindow"), None)?;
        Ok(window_id(&reply, "PickedWindow"))
    }

    /// Takes the picture and returns the file niri wrote it to: where its `screenshot-path`
    /// setting says, or when that is switched off, a file in the runtime directory.
    pub fn screenshot(&self, shot: Shot) -> io::Result<PathBuf> {
        if let Some(path) = self.capture(shot, None)? {
            return Ok(path);
        }
        let path = fallback_path()?;
        self.capture(shot, Some(&path))?
            .ok_or_else(|| io::Error::other("niri wrote no screenshot file"))
    }

    /// Runs one screenshot action and waits for its `ScreenshotCaptured` event; the event's
    /// path is `None` when niri did not write a file.
    fn capture(&self, shot: Shot, path: Option<&Path>) -> io::Result<Option<PathBuf>> {
        let deadline = Instant::now() + TIMEOUT;
        let mut events = BufReader::new(self.connect()?);
        events.get_mut().write_all(b"\"EventStream\"\n")?;
        let mut line = String::new();
        read_line(&mut events, &mut line, deadline)?;
        parse_reply(&line).map_err(io::Error::other)?;

        self.call(&action_request(shot, path), Some(TIMEOUT))?;
        loop {
            line.clear();
            read_line(&mut events, &mut line, deadline)?;
            if let Some(captured) = captured_path(&line) {
                return Ok(captured.map(PathBuf::from));
            }
        }
    }

    fn connect(&self) -> io::Result<UnixStream> {
        UnixStream::connect(&self.socket)
    }

    /// Sends one request and returns the payload of niri's `Ok` reply.
    fn call(&self, request: &Value, timeout: Option<Duration>) -> io::Result<Value> {
        let mut stream = self.connect()?;
        stream.set_read_timeout(timeout)?;
        writeln!(stream, "{request}")?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        parse_reply(&line).map_err(io::Error::other)
    }
}

/// Reads one line, giving up at `deadline` however many other events arrive meanwhile.
fn read_line(
    stream: &mut BufReader<UnixStream>,
    line: &mut String,
    deadline: Instant,
) -> io::Result<()> {
    let left = deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "niri took no screenshot"))?;
    stream.get_ref().set_read_timeout(Some(left))?;
    match stream.read_line(line)? {
        0 => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "niri closed the event stream",
        )),
        _ => Ok(()),
    }
}

/// A file in the runtime directory, for when niri's own `screenshot-path` is off.
fn fallback_path() -> io::Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(crate::APP_ID);
    std::fs::create_dir_all(&dir)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok(dir.join(format!("screenshot-{nanos}.png")))
}

// The wire format

/// The payload of a reply line: `{"Ok": payload}` or `{"Err": "message"}`.
fn parse_reply(line: &str) -> Result<Value, String> {
    let mut reply: Value =
        serde_json::from_str(line).map_err(|e| format!("unreadable niri reply: {e}"))?;
    if let Some(payload) = reply.get_mut("Ok") {
        return Ok(payload.take());
    }
    match reply.get("Err") {
        Some(Value::String(message)) => Err(format!("niri refused: {message}")),
        _ => Err("unexpected niri reply".into()),
    }
}

/// The id of the window in a reply such as `{"FocusedWindow": {"id": 3, ...}}`; `None` when
/// the payload is `null`, which is how niri says "no such window".
fn window_id(payload: &Value, variant: &str) -> Option<u64> {
    payload.get(variant)?.get("id")?.as_u64()
}

/// The screenshot action for `shot`, saved at `path` (absolute) or niri's configured one.
/// The file is always written: the portal has to return one.
fn action_request(shot: Shot, path: Option<&Path>) -> Value {
    let path = path.map(|p| p.to_string_lossy().into_owned());
    match shot {
        Shot::Screen { pointer } => json!({"Action": {"ScreenshotScreen": {
            "write_to_disk": true,
            "show_pointer": pointer,
            "path": path,
        }}}),
        Shot::Window { id, pointer } => json!({"Action": {"ScreenshotWindow": {
            "id": id,
            "write_to_disk": true,
            "show_pointer": pointer,
            "path": path,
        }}}),
    }
}

/// For a `ScreenshotCaptured` event line, the path it names (`None` inside when no file was
/// written); `None` for any other event.
fn captured_path(line: &str) -> Option<Option<String>> {
    let event: Value = serde_json::from_str(line).ok()?;
    let captured = event.get("ScreenshotCaptured")?;
    Some(captured.get("path")?.as_str().map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_payload_or_refusal() {
        let ok = parse_reply(r#"{"Ok":{"FocusedWindow":{"id":27,"title":"x"}}}"#).unwrap();
        assert_eq!(window_id(&ok, "FocusedWindow"), Some(27));

        let err = parse_reply(r#"{"Err":"path must be absolute: rel"}"#).unwrap_err();
        assert_eq!(err, "niri refused: path must be absolute: rel");

        assert!(parse_reply("not json").is_err());
        assert!(parse_reply(r#"{"Other":1}"#).is_err());
    }

    #[test]
    fn no_window_is_none() {
        let none = parse_reply(r#"{"Ok":{"PickedWindow":null}}"#).unwrap();
        assert_eq!(window_id(&none, "PickedWindow"), None);
        let none = parse_reply(r#"{"Ok":{"FocusedWindow":null}}"#).unwrap();
        assert_eq!(window_id(&none, "FocusedWindow"), None);
        let picked = parse_reply(r#"{"Ok":{"PickedWindow":{"id":9}}}"#).unwrap();
        assert_eq!(window_id(&picked, "PickedWindow"), Some(9));
    }

    #[test]
    fn window_action_names_the_window_and_the_file() {
        let request = action_request(
            Shot::Window {
                id: 12,
                pointer: true,
            },
            Some(Path::new("/run/user/1000/shot.png")),
        );
        assert_eq!(
            request,
            json!({"Action": {"ScreenshotWindow": {
                "id": 12,
                "write_to_disk": true,
                "show_pointer": true,
                "path": "/run/user/1000/shot.png",
            }}})
        );
    }

    #[test]
    fn screen_action_leaves_the_path_to_niri() {
        let request = action_request(Shot::Screen { pointer: false }, None);
        assert_eq!(
            request,
            json!({"Action": {"ScreenshotScreen": {
                "write_to_disk": true,
                "show_pointer": false,
                "path": null,
            }}})
        );
    }

    #[test]
    fn only_the_capture_event_ends_the_wait() {
        assert_eq!(
            captured_path(r#"{"WorkspacesChanged":{"workspaces":[]}}"#),
            None
        );
        assert_eq!(
            captured_path(r#"{"ScreenshotCaptured":{"path":"/home/a/Screenshot.png"}}"#),
            Some(Some("/home/a/Screenshot.png".to_string()))
        );
        assert_eq!(
            captured_path(r#"{"ScreenshotCaptured":{"path":null}}"#),
            Some(None)
        );
    }
}
