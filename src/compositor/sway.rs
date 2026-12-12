//! sway's IPC (the i3 protocol): `i3-ipc`, a native-endian length and type, then JSON.

use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
};

use serde_json::Value;

const MAGIC: &[u8; 6] = b"i3-ipc";

/// Message types this backend sends.
pub const RUN_COMMAND: u32 = 0;
pub const SUBSCRIBE: u32 = 2;
pub const GET_TREE: u32 = 4;

/// Event types (the high bit set) among the subscribable ones.
pub const EVENT_WORKSPACE: u32 = 0x8000_0000;
pub const EVENT_WINDOW: u32 = 0x8000_0003;
pub const EVENT_SHUTDOWN: u32 = 0x8000_0006;

/// sway's socket: `$SWAYSOCK`, else the only `sway-ipc.<uid>.<pid>.sock` in the runtime
/// directory whose sway still runs.
pub fn socket() -> Option<PathBuf> {
    if let Some(path) = super::var("SWAYSOCK") {
        return Some(PathBuf::from(path));
    }
    let prefix = format!("sway-ipc.{}.", nix::unistd::getuid());
    let mut found = std::fs::read_dir(super::runtime_dir())
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(&prefix)?.strip_suffix(".sock"))
                .and_then(|pid| pid.parse::<u32>().ok())
                .is_some_and(|pid| PathBuf::from(format!("/proc/{pid}")).exists())
        });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// One connection to sway.
pub struct Ipc {
    stream: UnixStream,
}

impl Ipc {
    /// Connects with [`super::IPC_TIMEOUT`] on replies, so a hung sway cannot block the
    /// caller for good; [`Ipc::subscribe`] lifts it for the event stream.
    pub fn connect() -> io::Result<Self> {
        let path = socket().ok_or_else(|| io::Error::other("sway's IPC socket is not found"))?;
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(super::IPC_TIMEOUT))?;
        stream.set_write_timeout(Some(super::IPC_TIMEOUT))?;
        Ok(Self { stream })
    }

    /// Sends one message and returns its reply's payload.
    pub fn request(&mut self, kind: u32, payload: &str) -> io::Result<Value> {
        self.send(kind, payload)?;
        let (_, reply) = self.receive()?;
        Ok(reply)
    }

    /// Runs `commands` (separated by `;` or newlines); the error names the first that failed.
    pub fn run(&mut self, commands: &str) -> io::Result<()> {
        let reply = self.request(RUN_COMMAND, commands)?;
        command_errors(&reply).map_or(Ok(()), |e| Err(io::Error::other(e)))
    }

    /// Subscribes to `events` (`["window", "workspace"]`); read them with [`Ipc::event`].
    pub fn subscribe(&mut self, events: &[&str]) -> io::Result<()> {
        let names = serde_json::to_string(events).map_err(io::Error::other)?;
        let reply = self.request(SUBSCRIBE, &names)?;
        if reply["success"] == true {
            // Events come whenever something happens, which may be never.
            self.stream.set_read_timeout(None)
        } else {
            Err(io::Error::other(format!(
                "sway refused the subscription: {reply}"
            )))
        }
    }

    /// The next event: its type (with the high bit) and payload.
    pub fn event(&mut self) -> io::Result<(u32, Value)> {
        self.receive()
    }

    fn send(&mut self, kind: u32, payload: &str) -> io::Result<()> {
        let len = u32::try_from(payload.len()).map_err(io::Error::other)?;
        let mut message = Vec::with_capacity(14 + payload.len());
        message.extend_from_slice(MAGIC);
        message.extend_from_slice(&len.to_ne_bytes());
        message.extend_from_slice(&kind.to_ne_bytes());
        message.extend_from_slice(payload.as_bytes());
        self.stream.write_all(&message)
    }

    fn receive(&mut self) -> io::Result<(u32, Value)> {
        let mut header = [0u8; 14];
        self.stream.read_exact(&mut header)?;
        if &header[..6] != MAGIC {
            return Err(io::Error::other("not an i3-ipc message"));
        }
        let len = u32::from_ne_bytes(header[6..10].try_into().expect("4 bytes"));
        let kind = u32::from_ne_bytes(header[10..14].try_into().expect("4 bytes"));
        let mut payload = vec![0; len as usize];
        self.stream.read_exact(&mut payload)?;
        let value = serde_json::from_slice(&payload).map_err(io::Error::other)?;
        Ok((kind, value))
    }
}

/// The errors in a `RUN_COMMAND` reply (one `{success, error}` per command), joined.
fn command_errors(reply: &Value) -> Option<String> {
    let errors: Vec<String> = reply
        .as_array()?
        .iter()
        .filter(|r| r["success"] != true)
        .map(|r| r["error"].as_str().unwrap_or("failed").to_owned())
        .collect();
    (!errors.is_empty()).then(|| errors.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_errors_are_joined() {
        let ok: Value = serde_json::from_str(r#"[{"success": true}]"#).unwrap();
        assert_eq!(command_errors(&ok), None);
        let bad: Value = serde_json::from_str(
            r#"[{"success": true}, {"success": false, "error": "Unknown key 'Foo'"}]"#,
        )
        .unwrap();
        assert_eq!(command_errors(&bad).as_deref(), Some("Unknown key 'Foo'"));
    }

    #[test]
    fn messages_round_trip() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut a, mut b) = (Ipc { stream: a }, Ipc { stream: b });
        a.send(GET_TREE, r#"{"major": 1}"#).unwrap();
        let (kind, value) = b.receive().unwrap();
        assert_eq!(kind, GET_TREE);
        assert_eq!(value["major"], 1);
    }

    /// Needs a running sway (`SWAYSOCK` and `WAYLAND_DISPLAY` name it), for example a headless
    /// one with two outputs of different scales: the layout the Wayland protocols report must
    /// be the layout sway itself has.
    #[test]
    #[ignore = "needs a running sway"]
    fn the_protocol_layout_is_the_layout_sway_has() {
        // `GET_OUTPUTS`, which nothing but this test sends.
        let reply = Ipc::connect()
            .expect("sway's socket")
            .request(3, "")
            .expect("sway lists its outputs");
        let mut sway: Vec<(String, i64, i64, i64, i64, f64)> = reply
            .as_array()
            .expect("an array of outputs")
            .iter()
            .filter(|o| o["active"].as_bool() == Some(true))
            .map(|o| {
                let rect = &o["rect"];
                (
                    o["name"].as_str().expect("a name").to_owned(),
                    rect["x"].as_i64().expect("x"),
                    rect["y"].as_i64().expect("y"),
                    rect["width"].as_i64().expect("width"),
                    rect["height"].as_i64().expect("height"),
                    o["scale"].as_f64().expect("a scale"),
                )
            })
            .collect();
        let mut ours: Vec<_> = crate::outputs::list()
            .expect("the outputs")
            .into_iter()
            .map(|o| {
                let scale = o.scale();
                (
                    o.name,
                    i64::from(o.x),
                    i64::from(o.y),
                    i64::from(o.width),
                    i64::from(o.height),
                    scale,
                )
            })
            .collect();
        sway.sort_by(|a, b| a.0.cmp(&b.0));
        ours.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            sway.len(),
            ours.len(),
            "the same outputs: {sway:?} {ours:?}"
        );
        for (theirs, ours) in sway.iter().zip(&ours) {
            assert_eq!(theirs.0, ours.0);
            assert_eq!(
                (theirs.1, theirs.2, theirs.3, theirs.4),
                (ours.1, ours.2, ours.3, ours.4),
                "the rectangle of {}",
                theirs.0
            );
            assert!(
                (theirs.5 - ours.5).abs() < 0.01,
                "the scale of {}: {} against {}",
                theirs.0,
                theirs.5,
                ours.5
            );
        }
    }
}
