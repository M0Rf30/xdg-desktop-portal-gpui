//! `org.freedesktop.impl.portal.Lockdown`: the `[lockdown]` table of `config.toml` as
//! properties. A client may also set one; the value then holds until the file changes that key.

use zbus::Connection;

use crate::{
    OBJECT_PATH,
    bridge::Ui,
    config::{self, Lockdown},
};

pub struct Portal {
    state: Lockdown,
}

impl Portal {
    pub fn new(_ui: Ui) -> Self {
        config::follow(apply_changes);
        Self {
            state: config::snapshot().lockdown,
        }
    }
}

/// Copies each flag a reload changed into the exported object and announces it with
/// `PropertiesChanged`.
async fn apply_changes(connection: Connection, mut changes: config::Changes) {
    let iface = match connection
        .object_server()
        .interface::<_, Portal>(OBJECT_PATH)
        .await
    {
        Ok(iface) => iface,
        Err(e) => return log::warn!("cannot update the Lockdown properties: {e}"),
    };
    while let Some((old, new)) = changes.next().await {
        let (old, new) = (old.lockdown, new.lockdown);
        let mut portal = iface.get_mut().await;
        let emitter = iface.signal_emitter();
        macro_rules! sync {
            ($($flag:ident => $changed:ident),*) => {$(
                if new.$flag != old.$flag && portal.state.$flag != new.$flag {
                    portal.state.$flag = new.$flag;
                    if let Err(e) = portal.$changed(emitter).await {
                        log::warn!("cannot emit PropertiesChanged for {}: {e}", stringify!($flag));
                    }
                }
            )*};
        }
        sync!(
            disable_printing => disable_printing_changed,
            disable_save_to_disk => disable_save_to_disk_changed,
            disable_application_handlers => disable_application_handlers_changed,
            disable_location => disable_location_changed,
            disable_camera => disable_camera_changed,
            disable_microphone => disable_microphone_changed,
            disable_sound_output => disable_sound_output_changed
        );
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Lockdown")]
impl Portal {
    #[zbus(property, name = "disable-printing")]
    fn disable_printing(&self, #[zbus(connection)] connection: &Connection) -> bool {
        config::attach(connection);
        self.state.disable_printing
    }

    #[zbus(property, name = "disable-printing")]
    fn set_disable_printing(&mut self, value: bool) {
        self.state.disable_printing = value;
    }

    #[zbus(property, name = "disable-save-to-disk")]
    fn disable_save_to_disk(&self, #[zbus(connection)] connection: &Connection) -> bool {
        config::attach(connection);
        self.state.disable_save_to_disk
    }

    #[zbus(property, name = "disable-save-to-disk")]
    fn set_disable_save_to_disk(&mut self, value: bool) {
        self.state.disable_save_to_disk = value;
    }

    #[zbus(property, name = "disable-application-handlers")]
    fn disable_application_handlers(&self, #[zbus(connection)] connection: &Connection) -> bool {
        config::attach(connection);
        self.state.disable_application_handlers
    }

    #[zbus(property, name = "disable-application-handlers")]
    fn set_disable_application_handlers(&mut self, value: bool) {
        self.state.disable_application_handlers = value;
    }

    #[zbus(property, name = "disable-location")]
    fn disable_location(&self, #[zbus(connection)] connection: &Connection) -> bool {
        config::attach(connection);
        self.state.disable_location
    }

    #[zbus(property, name = "disable-location")]
    fn set_disable_location(&mut self, value: bool) {
        self.state.disable_location = value;
    }

    #[zbus(property, name = "disable-camera")]
    fn disable_camera(&self, #[zbus(connection)] connection: &Connection) -> bool {
        config::attach(connection);
        self.state.disable_camera
    }

    #[zbus(property, name = "disable-camera")]
    fn set_disable_camera(&mut self, value: bool) {
        self.state.disable_camera = value;
    }

    #[zbus(property, name = "disable-microphone")]
    fn disable_microphone(&self, #[zbus(connection)] connection: &Connection) -> bool {
        config::attach(connection);
        self.state.disable_microphone
    }

    #[zbus(property, name = "disable-microphone")]
    fn set_disable_microphone(&mut self, value: bool) {
        self.state.disable_microphone = value;
    }

    #[zbus(property, name = "disable-sound-output")]
    fn disable_sound_output(&self, #[zbus(connection)] connection: &Connection) -> bool {
        config::attach(connection);
        self.state.disable_sound_output
    }

    #[zbus(property, name = "disable-sound-output")]
    fn set_disable_sound_output(&mut self, value: bool) {
        self.state.disable_sound_output = value;
    }
}
