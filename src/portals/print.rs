//! `org.freedesktop.impl.portal.Print`: the print dialog and the hand-off to CUPS.
//!
//! `PreparePrint` shows the dialog and returns GTK-style settings and a page setup, plus
//! a token. `Print` with that token sends the document without asking again; without one
//! it shows the dialog first. A document is printed by piping it to `lp`, or copied to a
//! file when the user chose "Print to file".

mod cups;
mod dialog;
mod job;

use std::{
    collections::{BTreeMap, HashMap},
    fs::{File, OpenOptions},
    hash::{BuildHasher, Hasher},
    io,
    os::{
        fd::OwnedFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

use crate::{
    bridge::{Ui, unblock},
    desktop,
    request::{self, Results},
};
use dialog::{PrintDialog, Spec};
use job::{Destination, FileFormat, Initial, Job};

/// How long a token from `PreparePrint` stays usable.
const TOKEN_LIFETIME: Duration = Duration::from_secs(60 * 60);

type Dict = HashMap<String, OwnedVariant>;

struct Prepared {
    app_id: String,
    job: Job,
    at: Instant,
}

pub struct Portal {
    ui: Ui,
    tokens: Arc<Mutex<HashMap<u32, Prepared>>>,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self {
            ui,
            tokens: Arc::default(),
        }
    }

    /// Remembers `job` for `app_id` and returns the token that finds it again.
    fn remember(&self, app_id: &str, job: &Job) -> u32 {
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens.retain(|_, p| p.at.elapsed() < TOKEN_LIFETIME);
        let token = loop {
            // The hasher's keys are random per instance, which makes the token unguessable.
            let token = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish() as u32;
            if token != 0 && !tokens.contains_key(&token) {
                break token;
            }
        };
        tokens.insert(
            token,
            Prepared {
                app_id: app_id.to_string(),
                job: job.clone(),
                at: Instant::now(),
            },
        );
        token
    }

    /// The job behind `token`, if it is the app's own and still fresh.
    fn recall(&self, app_id: &str, token: u32) -> Option<Job> {
        let tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens
            .get(&token)
            .filter(|p| p.app_id == app_id && p.at.elapsed() < TOKEN_LIFETIME)
            .map(|p| p.job.clone())
    }

    fn forget(&self, token: u32) {
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&token);
    }
}

fn boolean(options: &Dict, key: &str) -> bool {
    options
        .get(key)
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
        .unwrap_or(false)
}

fn string(options: &Dict, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .filter(|s| !s.is_empty())
}

/// The file formats the app can write; all of them when it does not say.
fn file_formats(options: &Dict) -> Vec<FileFormat> {
    match options
        .get("supported_output_file_formats")
        .and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok())
    {
        Some(names) => FileFormat::ALL
            .into_iter()
            .filter(|f| names.iter().any(|n| FileFormat::parse(n) == Some(*f)))
            .collect(),
        None => FileFormat::ALL.to_vec(),
    }
}

/// An `a{sv}` of settings or page setup flattened to text; numbers and booleans are
/// written the way GTK stores them.
fn flatten(dict: &Dict) -> BTreeMap<String, String> {
    dict.iter()
        .filter_map(|(key, value)| {
            let value = value.try_clone().ok()?;
            let text = match String::try_from(value.try_clone().ok()?) {
                Ok(s) => s,
                Err(_) => {
                    if let Ok(d) = f64::try_from(value.try_clone().ok()?) {
                        d.to_string()
                    } else if let Ok(b) = bool::try_from(value.try_clone().ok()?) {
                        b.to_string()
                    } else if let Ok(i) = i32::try_from(value.try_clone().ok()?) {
                        i.to_string()
                    } else if let Ok(u) = u32::try_from(value) {
                        u.to_string()
                    } else {
                        return None;
                    }
                }
            };
            Some((key.clone(), text))
        })
        .collect()
}

/// GTK's mnemonic marker removed from a button label: `_Print` → `Print`, `__` → `_`.
pub(super) fn accept_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars();
    while let Some(c) = chars.next() {
        if c == '_' {
            match chars.next() {
                Some('_') => out.push('_'),
                Some(next) => out.push(next),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn variant<'a, T: Into<Variant<'a>>>(value: T) -> OwnedVariant {
    value
        .into()
        .try_into()
        .expect("settings contain no file descriptors")
}

fn string_dict(map: BTreeMap<String, String>) -> OwnedVariant {
    let dict: Dict = map.into_iter().map(|(k, v)| (k, variant(v))).collect();
    variant(dict)
}

fn page_setup_dict(setup: job::PageSetup) -> OwnedVariant {
    let mut dict = Dict::new();
    if let Some(ppd) = setup.ppd_name {
        dict.insert("PPDName".into(), variant(ppd));
    }
    dict.insert("Name".into(), variant(setup.name));
    dict.insert("DisplayName".into(), variant(setup.display_name));
    if let Some((w, h)) = setup.size {
        dict.insert("Width".into(), variant(w));
        dict.insert("Height".into(), variant(h));
    }
    dict.insert("MarginTop".into(), variant(setup.margins.top));
    dict.insert("MarginBottom".into(), variant(setup.margins.bottom));
    dict.insert("MarginLeft".into(), variant(setup.margins.left));
    dict.insert("MarginRight".into(), variant(setup.margins.right));
    dict.insert("Orientation".into(), variant(setup.orientation));
    variant(dict)
}

/// Opens the dialog, a child of `parent_window`, and waits for the user's choices; `None` when
/// it was cancelled.
#[allow(clippy::too_many_arguments)]
async fn ask(
    ui: &Ui,
    app_id: &str,
    parent_window: &str,
    title: String,
    accept_label: String,
    initial: Initial,
    file_formats: Vec<FileFormat>,
    has_current_page: bool,
    has_selected_pages: bool,
) -> Result<Option<Job>, crate::dialog::Unavailable> {
    let listing = unblock(cups::list).await;
    let requester = if app_id.is_empty() {
        None
    } else {
        let id = app_id.to_owned();
        Some(unblock(move || desktop::app_info(&id).name).await)
    };
    let spec = Spec {
        title,
        requester,
        accept_label,
        initial,
        file_formats,
        has_current_page,
        has_selected_pages,
        listing,
    };
    crate::dialog::show(
        ui,
        crate::dialog::Options::new(rust_i18n::t!("print.print").into_owned(), 520.0, 660.0)
            .resizable()
            .parent(parent_window),
        move |reply, window, cx| PrintDialog::new(spec, reply, window, cx),
    )
    .await
}

/// Sends the document in `fd` where the job says. Blocking.
fn submit(job: &Job, title: &str, fd: OwnedFd) -> Result<(), String> {
    match &job.destination {
        Destination::Printer(_) => {
            let args = job.lp_args(title).ok_or("not a printer job")?;
            cups::print(&args, fd)
        }
        Destination::File { path, .. } => {
            write_output(path, fd).map_err(|e| format!("cannot write {}: {e}", path.display()))
        }
    }
}

/// Copies the document in `fd` to `path`. The dialog already warned that an existing file is
/// replaced, so one is truncated, unless it is the very file being read, which then already
/// holds the document. A new file is private (0600) and removed again when the copy fails. A
/// file that was not created here is never deleted. Blocking.
fn write_output(path: &Path, fd: OwnedFd) -> io::Result<()> {
    let _ = nix::unistd::lseek(&fd, 0, nix::unistd::Whence::SeekSet);
    let mut source = File::from(fd);
    let (mut out, created) = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => (file, true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let file = OpenOptions::new().write(true).open(path)?;
            let (from, to) = (source.metadata()?, file.metadata()?);
            if (from.dev(), from.ino()) == (to.dev(), to.ino()) {
                return Ok(());
            }
            // Devices and pipes have no length to cut.
            if to.is_file() {
                file.set_len(0)?;
            }
            (file, false)
        }
        Err(e) => return Err(e),
    };
    io::copy(&mut source, &mut out)
        .map(|_| ())
        .inspect_err(|_| {
            if created {
                let _ = std::fs::remove_file(path);
            }
        })
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Print")]
impl Portal {
    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    async fn prepare_print(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        settings: Dict,
        page_setup: Dict,
        options: Dict,
    ) -> (u32, Results) {
        let initial = Initial::new(&flatten(&settings), &flatten(&page_setup));
        let formats = file_formats(&options);
        let label = string(&options, "accept_label")
            .map(|l| accept_label(&l))
            .unwrap_or_else(|| rust_i18n::t!("print.print").into_owned());
        let (current, selected) = (
            boolean(&options, "has_current_page"),
            boolean(&options, "has_selected_pages"),
        );
        let ui = self.ui.clone();
        let work = async {
            let asked = ask(
                &ui,
                &app_id,
                &parent_window,
                title,
                label,
                initial,
                formats,
                current,
                selected,
            )
            .await;
            let job = match crate::dialog::answered(asked) {
                Ok(job) => job,
                Err(response) => return response,
            };
            let token = self.remember(&app_id, &job);
            let mut results = Results::new();
            results.insert("settings".into(), string_dict(job.settings()));
            results.insert("page-setup".into(), page_setup_dict(job.page_setup()));
            results.insert("token".into(), variant(token));
            (request::SUCCESS, results)
        };
        request::run(connection, handle, work).await
    }

    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    async fn print(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        fd: zbus::OwnedFd,
        options: Dict,
    ) -> (u32, Results) {
        let token = options
            .get("token")
            .and_then(|v| u32::try_from(v.try_clone().ok()?).ok());
        let prepared = token.and_then(|t| self.recall(&app_id, t));
        let formats = file_formats(&options);
        let ui = self.ui.clone();
        let work = async {
            let job = match prepared {
                Some(mut job) => {
                    job.leave_pages_to_app();
                    job
                }
                None => {
                    let asked = ask(
                        &ui,
                        &app_id,
                        &parent_window,
                        title.clone(),
                        rust_i18n::t!("print.print").into_owned(),
                        Initial::default(),
                        formats,
                        false,
                        false,
                    )
                    .await;
                    match crate::dialog::answered(asked) {
                        Ok(job) => job,
                        Err(response) => return response,
                    }
                }
            };
            let fd = OwnedFd::from(fd);
            let document = title.clone();
            let sent = {
                let job = job.clone();
                unblock(move || submit(&job, &document, fd)).await
            };
            match sent {
                Ok(()) => {
                    if let Some(token) = token {
                        self.forget(token);
                    }
                    (request::SUCCESS, Results::new())
                }
                Err(e) => {
                    log::warn!("printing failed: {e}");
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

    fn source(text: &str) -> OwnedFd {
        use std::io::{Seek, Write};
        let mut f = tempfile_in_tmp();
        f.write_all(text.as_bytes()).unwrap();
        f.seek(io::SeekFrom::End(0)).unwrap();
        f.into()
    }

    fn tempfile_in_tmp() -> File {
        let dir = std::env::temp_dir().join(format!("xdpg-src-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{:?}", std::thread::current().id()).replace(['(', ')'], ""));
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        f
    }

    #[test]
    fn output_is_private_and_copied_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("xdpg-out-new-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        write_output(&path, source("hello")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn existing_output_is_replaced_not_removed() {
        let path = std::env::temp_dir().join(format!("xdpg-out-old-{}", std::process::id()));
        std::fs::write(&path, "a much longer previous content").unwrap();
        write_output(&path, source("new")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn printing_a_file_onto_itself_keeps_it() {
        let path = std::env::temp_dir().join(format!("xdpg-out-self-{}", std::process::id()));
        std::fs::write(&path, "the document").unwrap();
        write_output(&path, File::open(&path).unwrap().into()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "the document");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn mnemonics_are_stripped_from_the_accept_label() {
        assert_eq!(accept_label("_Print"), "Print");
        assert_eq!(accept_label("Save __as"), "Save _as");
        assert_eq!(accept_label("Drucken"), "Drucken");
        assert_eq!(accept_label("end_"), "end");
    }

    #[test]
    fn settings_are_flattened_to_text() {
        let mut dict = Dict::new();
        dict.insert("printer".into(), variant("Office".to_string()));
        dict.insert("Width".into(), variant(210.5_f64));
        dict.insert("flag".into(), variant(true));
        dict.insert("n".into(), variant(3_i32));
        let flat = flatten(&dict);
        assert_eq!(flat["printer"], "Office");
        assert_eq!(flat["Width"], "210.5");
        assert_eq!(flat["flag"], "true");
        assert_eq!(flat["n"], "3");
    }

    #[test]
    fn app_may_support_only_some_output_formats() {
        let mut options = Dict::new();
        assert_eq!(file_formats(&options), FileFormat::ALL);
        options.insert(
            "supported_output_file_formats".into(),
            variant(vec![
                "pdf".to_string(),
                "SVG".to_string(),
                "odt".to_string(),
            ]),
        );
        assert_eq!(file_formats(&options), [FileFormat::Pdf, FileFormat::Svg]);
        options.insert(
            "supported_output_file_formats".into(),
            variant(Vec::<String>::new()),
        );
        assert!(file_formats(&options).is_empty());
    }

    #[test]
    fn tokens_belong_to_the_app_that_prepared_them() {
        let portal = Portal::new(crate::bridge::channel().0);
        let job = test_job();
        let token = portal.remember("org.example.App", &job);
        assert_ne!(token, 0);
        assert_eq!(portal.recall("org.example.App", token), Some(job));
        assert_eq!(portal.recall("org.example.Other", token), None);
        assert_eq!(portal.recall("org.example.App", token ^ 1), None);
        portal.forget(token);
        assert_eq!(portal.recall("org.example.App", token), None);
    }

    fn test_job() -> Job {
        Job {
            destination: Destination::Printer("P".into()),
            copies: 1,
            collate: true,
            pages: job::PagesMode::All,
            ranges: Vec::new(),
            orientation: job::Orientation::Portrait,
            media: cups::Media::from_value("A4"),
            lp_media: None,
            duplex: None,
            color: true,
            color_option: None,
            margins: job::Margins::default(),
            scale: 100.0,
            options: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}
