//! How a compositor bind tells the running portal that its key was pressed.
//!
//! The bind spawns this binary as `--activate APP SHORTCUT` (and, where the compositor
//! reports key releases, `--deactivate APP SHORTCUT`). That process calls the private interface below on
//! the portal's bus name and exits; the portal then emits the portal signal. The interface
//! and path are the project's own so they cannot be mistaken for, or collide with, any
//! `org.freedesktop.impl.portal` name.

use futures::executor::block_on;
use zbus::{Connection, fdo::DBusProxy, names::BusName};

use crate::BUS_NAME;

pub const OBJECT_PATH: &str = "/io/github/M0Rf30/PortalGpui";
pub const INTERFACE: &str = "io.github.M0Rf30.PortalGpui.Shortcuts";

/// The two calls a bind makes.
#[derive(Clone, Copy)]
pub enum Event {
    Activate,
    Deactivate,
}

impl Event {
    fn method(self) -> &'static str {
        match self {
            Event::Activate => "Activate",
            Event::Deactivate => "Deactivate",
        }
    }
}

/// Reports `event` of `shortcut_id` of `app_id` to the running portal. The activation token
/// the compositor hands to the processes its binds spawn travels along, so the application can use it
/// to raise a window.
pub fn send(event: Event, app_id: &str, shortcut_id: &str) -> Result<(), String> {
    block_on(async {
        let connection = Connection::session()
            .await
            .map_err(|e| format!("no session bus: {e}"))?;
        // Calling a name nobody owns would start the portal just to ignore the call: no
        // session, so nothing is bound.
        let name = BusName::try_from(BUS_NAME).expect("a valid bus name");
        let running = DBusProxy::new(&connection)
            .await
            .map_err(|e| format!("cannot ask the bus: {e}"))?
            .name_has_owner(name)
            .await
            .map_err(|e| format!("cannot ask the bus: {e}"))?;
        if !running {
            return Err(format!("{BUS_NAME} is not running"));
        }
        let token = std::env::var("XDG_ACTIVATION_TOKEN").unwrap_or_default();
        connection
            .call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some(INTERFACE),
                event.method(),
                &(app_id, shortcut_id, token),
            )
            .await
            .map(|_| ())
            .map_err(|e| format!("{} failed: {e}", event.method()))
    })
}
