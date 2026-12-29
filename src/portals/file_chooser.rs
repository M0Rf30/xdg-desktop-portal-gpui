//! `org.freedesktop.impl.portal.FileChooser`: the open and save dialogs behind
//! `GtkFileChooserNative`, Qt's file dialogs and every sandboxed app's "Open…" and "Save as…".
//!
//! One dialog serves the three methods. [`options`] reads what the app asked for, [`view`]
//! is the dialog, and the rest is what it is made of: [`listing`] reads a folder,
//! [`places`] finds the sidebar's entries and the folder the app used last ([`mounts`] reads
//! the mounted disks and network shares, [`recent`] the recently used files, which the
//! dialog adds the chosen files to), [`thumbnails`] gives the list its previews, [`filter`]
//! and [`mime`] decide which files a filter lets through, and [`paths`] holds the path and
//! URI handling.

mod filter;
mod listing;
mod mime;
mod mounts;
mod options;
pub(crate) mod paths;
pub(super) mod places;
mod recent;
mod thumbnails;
mod view;

use std::path::PathBuf;

use rust_i18n::t;
use zbus::{Connection, OwnedObjectPath};

use crate::{
    bridge::{Ui, unblock},
    dialog,
    request::{self, Results},
};
use options::{Dict, Mode, Spec};
use view::{Chooser, Setup};

pub struct Portal {
    ui: Ui,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        ui.run(view::bind_keys);
        Self { ui }
    }

    /// Asks the user, and turns the answer into the request's response.
    #[allow(clippy::too_many_arguments)]
    async fn ask(
        &self,
        connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        mode: Mode,
        title: String,
        options: Dict,
    ) -> (u32, Results) {
        let title = if title.is_empty() {
            default_title(mode)
        } else {
            title
        };
        let spec = Spec::from_options(mode, title, &options);
        let ui = self.ui.clone();
        let work = async move {
            let setup = unblock({
                let (spec, app_id) = (spec.clone(), app_id.clone());
                move || prepare(spec, app_id)
            })
            .await;
            let window = dialog::Options::new(spec.title.clone(), 900.0, 600.0)
                .resizable()
                .parent(&parent_window);
            let answer = dialog::show(&ui, window, move |reply, window, cx| {
                Chooser::new(setup, reply, window, cx)
            })
            .await;
            let answer = match dialog::answered(answer) {
                Ok(answer) => answer,
                Err(response) => return response,
            };
            let folder = answer.folder.clone();
            // Folders are not documents: only files go in the recent list.
            let files = if matches!(
                spec.mode,
                Mode::Open {
                    directory: true,
                    ..
                }
            ) {
                Vec::new()
            } else {
                answer.paths.clone()
            };
            unblock(move || {
                places::remember_folder(&app_id, &folder);
                recent::remember(&app_id, &files, &mime::database());
            })
            .await;
            (request::SUCCESS, options::results(&spec, answer))
        };
        request::run(connection, handle, work).await
    }
}

fn default_title(mode: Mode) -> String {
    match mode {
        Mode::Open {
            directory: false,
            multiple: false,
        } => t!("file_chooser.title_open"),
        Mode::Open {
            directory: false,
            multiple: true,
        } => t!("file_chooser.title_open_many"),
        Mode::Open {
            directory: true,
            multiple: false,
        } => t!("file_chooser.title_folder"),
        Mode::Open {
            directory: true,
            multiple: true,
        } => t!("file_chooser.title_folders"),
        Mode::Save => t!("file_chooser.title_save"),
        Mode::SaveFiles => t!("file_chooser.title_save_files"),
    }
    .into_owned()
}

/// Reads the disk for what the dialog starts from: call it off the UI thread.
fn prepare(spec: Spec, app_id: String) -> Setup {
    let home = places::home();
    let folder = start_folder(&spec, &app_id).unwrap_or_else(|| home.clone());
    // Folders are not recorded as recent, so there is nothing to list when picking one.
    let recent = matches!(
        spec.mode,
        Mode::Open {
            directory: false,
            ..
        }
    )
    .then(|| t!("file_chooser.recent").into_owned());
    Setup {
        places: places::load(
            &t!("file_chooser.home"),
            &t!("file_chooser.file_system"),
            recent.as_deref(),
        ),
        db: mime::database(),
        spec,
        folder,
        home,
        app_id,
        recent_file: recent::file(),
        thumbnails: thumbnails::cache_root(),
    }
}

/// Where the dialog opens: the folder the app asked for, the one of the file it is saving
/// over, or the one this app used last.
fn start_folder(spec: &Spec, app_id: &str) -> Option<PathBuf> {
    let asked = spec.current_folder.clone();
    let of_file = spec
        .current_file
        .as_deref()
        .and_then(|f| f.parent())
        .map(PathBuf::from);
    [asked, of_file, places::last_folder(app_id)]
        .into_iter()
        .flatten()
        .find(|p| p.is_dir())
}

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl Portal {
    #[zbus(out_args("response", "results"))]
    async fn open_file(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Dict,
    ) -> (u32, Results) {
        let mode = Mode::open(&options);
        self.ask(
            connection,
            handle,
            app_id,
            parent_window,
            mode,
            title,
            options,
        )
        .await
    }

    #[zbus(out_args("response", "results"))]
    async fn save_file(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Dict,
    ) -> (u32, Results) {
        self.ask(
            connection,
            handle,
            app_id,
            parent_window,
            Mode::Save,
            title,
            options,
        )
        .await
    }

    #[zbus(out_args("response", "results"))]
    async fn save_files(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Dict,
    ) -> (u32, Results) {
        self.ask(
            connection,
            handle,
            app_id,
            parent_window,
            Mode::SaveFiles,
            title,
            options,
        )
        .await
    }
}
