//! xdg-desktop-portal-gpui: an `xdg-desktop-portal` backend whose dialogs are drawn with GPUI.
//!
//! The process owns [`BUS_NAME`] and serves every `org.freedesktop.impl.portal.*` interface it
//! implements at [`OBJECT_PATH`]. zbus runs the connection on its own executor thread; whatever
//! needs a window is handed to the GPUI main thread through [`bridge::Ui`].

mod bridge;
mod capture;
mod compositor;
mod config;
mod data_control;
mod desktop;
mod dialog;
mod eis;
mod frontend;
mod i18n;
mod idle_inhibit;
mod input;
mod input_capture;
mod memory;
mod outputs;
mod pipewire_stream;

// Translations from locales/*.yml, compiled in; English is the fallback for missing keys.
rust_i18n::i18n!("locales", fallback = "en");
mod portals;
mod request;
mod shortcuts;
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

Run by the compositor binds of the GlobalShortcuts portal (the niri bind
file, or the binds the portal sends to sway and Hyprland), not by hand.
Arguments the portal could not pass as they are come hex-encoded after '=':
  --activate APP SHORTCUT    tell the running portal that the key of SHORTCUT
                             of the application APP was pressed
  --deactivate APP SHORTCUT  the same for the key being released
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
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-r" | "--replace" => replace = true,
            "-h" | "--help" => return print!("{USAGE}"),
            "--version" => {
                return println!("xdg-desktop-portal-gpui {}", env!("CARGO_PKG_VERSION"));
            }
            "--activate" | "--deactivate" => {
                let event = if arg == "--activate" {
                    shortcuts::activation::Event::Activate
                } else {
                    shortcuts::activation::Event::Deactivate
                };
                let (Some(app), Some(shortcut)) = (args.next(), args.next()) else {
                    eprintln!(
                        "xdg-desktop-portal-gpui: {arg} needs an application and a shortcut\n\n{USAGE}"
                    );
                    std::process::exit(2);
                };
                if let Err(e) = shortcuts::activation::send(event, &app, &shortcut) {
                    eprintln!("xdg-desktop-portal-gpui: {e}");
                    std::process::exit(1);
                }
                return;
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
            memory::release_when_idle(cx);
            bridge::pump(jobs, cx);
            theme::follow_portal_settings(connection.clone(), ui.clone());
        });
}
