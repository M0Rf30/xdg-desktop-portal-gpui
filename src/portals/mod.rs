//! The `org.freedesktop.impl.portal.*` interfaces, one module each, all served at
//! [`OBJECT_PATH`].

mod access;
mod account;
mod app_chooser;
mod background;
mod clipboard;
mod dynamic_launcher;
mod email;
mod file_chooser;
mod global_shortcuts;
mod inhibit;
mod input_capture;
mod lockdown;
mod notification;
mod print;
mod remote_desktop;
mod screencast;
mod screenshot;
mod secret;
mod settings;
mod usb;
mod wallpaper;

use zbus::{Connection, connection::Builder};

use crate::{BUS_NAME, OBJECT_PATH, bridge::Ui};

/// Connects to the session bus, serves every interface, then takes [`BUS_NAME`] (so no
/// call arrives before the objects exist).
pub async fn serve(ui: Ui, replace: bool) -> zbus::Result<Connection> {
    // RemoteDesktop sessions live in ScreenCast's registry (the frontend selects their
    // sources through ScreenCast).
    let screencast = screencast::Portal::new(ui.clone());
    let sessions = screencast.sessions();
    let (shortcuts, activation) = global_shortcuts::pair(ui.clone());
    Builder::session()
        .serve_at(OBJECT_PATH, access::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, account::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, app_chooser::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, background::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, clipboard::Portal::new(sessions.clone()))
        .serve_at(OBJECT_PATH, dynamic_launcher::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, email::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, file_chooser::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, shortcuts)
        .serve_at(global_shortcuts::ACTIVATION_PATH, activation)
        .serve_at(OBJECT_PATH, inhibit::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, input_capture::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, lockdown::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, notification::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, print::Portal::new(ui.clone()))
        .serve_at(
            OBJECT_PATH,
            remote_desktop::Portal::new(ui.clone(), sessions),
        )
        .serve_at(OBJECT_PATH, screencast)
        .serve_at(OBJECT_PATH, screenshot::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, secret::Portal::default())
        .serve_at(OBJECT_PATH, settings::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, usb::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, wallpaper::Portal::new(ui))
        .name(BUS_NAME)
        .allow_name_replacements(true)
        .replace_existing_names(replace)
        .build()
        .await
}
