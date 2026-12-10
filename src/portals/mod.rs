//! The `org.freedesktop.impl.portal.*` interfaces, one module each, all served at
//! [`OBJECT_PATH`].

mod access;
mod account;
mod app_chooser;
mod background;
mod dynamic_launcher;
mod email;
mod inhibit;
mod lockdown;
mod notification;
mod print;
mod screencast;
mod screenshot;
mod settings;
mod usb;
mod wallpaper;

use zbus::{Connection, connection::Builder};

use crate::{BUS_NAME, OBJECT_PATH, bridge::Ui};

/// Connects to the session bus, serves every interface, then takes [`BUS_NAME`] (so no
/// call arrives before the objects exist).
pub async fn serve(ui: Ui, replace: bool) -> zbus::Result<Connection> {
    Builder::session()
        .serve_at(OBJECT_PATH, access::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, account::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, app_chooser::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, background::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, dynamic_launcher::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, email::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, inhibit::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, lockdown::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, notification::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, print::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, screencast::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, screenshot::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, settings::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, usb::Portal::new(ui.clone()))
        .serve_at(OBJECT_PATH, wallpaper::Portal::new(ui))
        .name(BUS_NAME)
        .allow_name_replacements(true)
        .replace_existing_names(replace)
        .build()
        .await
}
