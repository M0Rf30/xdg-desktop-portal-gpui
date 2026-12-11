//! xdg-desktop-portal-gpui: an `xdg-desktop-portal` backend whose dialogs are drawn with GPUI.
//!
//! The process owns [`BUS_NAME`] and serves every `org.freedesktop.impl.portal.*` interface it
//! implements at [`OBJECT_PATH`]. zbus runs the connection on its own executor thread; whatever
//! needs a window is handed to the GPUI main thread through [`bridge::Ui`].

mod bridge;
mod config;
mod desktop;
mod dialog;
mod i18n;
mod input;

// Translations from locales/*.yml, compiled in; English is the fallback for missing keys.
rust_i18n::i18n!("locales", fallback = "en");
mod portals;
mod request;
mod theme;
mod virtual_input;
mod widgets;

use gpui::App;
use gpui_platform::application;
use tracing_subscriber::EnvFilter;

/// Well-known name the frontend finds us by (`DBusName=` in `gpui.portal`).
pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.gpui";
/// Where every portal backend serves its interfaces.
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
/// Wayland `app_id` of the dialogs, for compositor window rules.
pub const APP_ID: &str = "xdg-desktop-portal-gpui";

const USAGE: &str = "\
Usage: xdg-desktop-portal-gpui [OPTION...]

An xdg-desktop-portal backend with GPUI dialogs. It is started by D-Bus
activation; running it by hand is only useful for debugging.

Options:
  -r, --replace   take over the bus name from a running instance
  -h, --help      show this help
  --version       show the version
";

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,wgpu=warn,naga=warn")),
        )
        .init();
    i18n::init();

    let mut replace = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-r" | "--replace" => replace = true,
            "-h" | "--help" => return print!("{USAGE}"),
            "--version" => {
                return println!("xdg-desktop-portal-gpui {}", env!("CARGO_PKG_VERSION"));
            }
            _ => {
                eprintln!("xdg-desktop-portal-gpui: unknown option {arg}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }

    let (ui, jobs) = bridge::channel();
    let connection = match futures::executor::block_on(portals::serve(ui.clone(), replace)) {
        Ok(connection) => connection,
        Err(zbus::Error::NameTaken) => {
            eprintln!(
                "xdg-desktop-portal-gpui: {BUS_NAME} is taken; use --replace to take it over"
            );
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("xdg-desktop-portal-gpui: cannot serve on the session bus: {e}");
            std::process::exit(1);
        }
    };
    log::info!("serving {BUS_NAME}");
    // Settings and Lockdown announce config changes from now on, not only after a first read.
    config::attach(&connection);

    // A daemon: closing the last dialog must not end the process.
    application()
        .with_quit_mode(gpui::QuitMode::Explicit)
        .with_assets(widgets::assets())
        .run(move |cx: &mut App| {
            theme::init(cx);
            input::bind_keys(cx);
            dialog::bind_keys(cx);
            bridge::pump(jobs, cx);
            theme::follow_portal_settings(connection.clone(), ui.clone());
        });
}
