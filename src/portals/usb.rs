//! `org.freedesktop.impl.portal.Usb`: asks the user which USB devices an app may open.
//!
//! The frontend has already checked that the app may ask for each device. The dialog lists
//! them with the identifying information the frontend reads from udev, lets the user tick
//! the ones to hand over and, for devices the app wants to write to, choose between
//! read-only and read-write access. The answer is a subset of the request, with the
//! access level granted for each device.

use std::collections::HashMap;

use gpui::{
    Context, FocusHandle, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder, px,
};
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

use crate::{
    bridge::{Ui, unblock},
    desktop,
    dialog::{self, Cancel, Confirm, Reply},
    request::{self, Results},
    theme::Theme,
    widgets::{self, Kind},
};

pub struct Portal {
    ui: Ui,
}

impl Portal {
    pub fn new(ui: Ui) -> Self {
        Self { ui }
    }
}

type Dict = HashMap<String, OwnedVariant>;

/// `(id, device information, access options)` as the frontend sends each device.
type RequestedDevice = (String, Dict, Dict);

fn string(dict: &Dict, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .filter(|s| !s.is_empty())
}

fn boolean(dict: &Dict, key: &str) -> Option<bool> {
    dict.get(key)
        .and_then(|v| bool::try_from(v.try_clone().ok()?).ok())
}

fn dict(dict: &Dict, key: &str) -> Dict {
    dict.get(key)
        .and_then(|v| Dict::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

/// Undoes udev's `\xNN` escaping of the `*_ENC` properties (`Logitech\x20Inc.`).
fn decode_udev(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'x'))
            .then(|| encoded.get(i + 2..i + 4))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

/// What the dialog shows about one device.
#[derive(Clone, Debug, PartialEq)]
struct Device {
    id: String,
    name: String,
    vendor: Option<String>,
    /// `vendor:product`, hexadecimal.
    usb_id: Option<String>,
    serial: Option<String>,
    device_file: Option<String>,
    /// The app asked to open the device read-write.
    wants_write: bool,
}

impl Device {
    fn from_request((id, info, access): RequestedDevice) -> Self {
        let properties = dict(&info, "properties");
        let prop = |key: &str| string(&properties, key);
        let vendor_id = prop("ID_VENDOR_ID");
        let model_id = prop("ID_MODEL_ID");
        let usb_id = match (&vendor_id, &model_id) {
            (Some(v), Some(m)) => Some(format!("{v}:{m}")),
            _ => None,
        };
        let model = prop("ID_MODEL_FROM_DATABASE")
            .or_else(|| prop("ID_MODEL_ENC").map(|s| decode_udev(&s)))
            .filter(|s| !s.is_empty());
        let vendor = prop("ID_VENDOR_FROM_DATABASE")
            .or_else(|| prop("ID_VENDOR_ENC").map(|s| decode_udev(&s)))
            .filter(|s| !s.is_empty());
        let name = model
            .or_else(|| {
                usb_id
                    .as_ref()
                    .map(|id| rust_i18n::t!("usb.device_id", id = id).into_owned())
            })
            .unwrap_or_else(|| rust_i18n::t!("usb.device").into_owned());
        Self {
            id,
            name,
            vendor,
            usb_id,
            serial: prop("ID_SERIAL_SHORT"),
            device_file: string(&info, "device-file"),
            wants_write: boolean(&access, "writable").unwrap_or(false),
        }
    }

    /// Second line of the row: manufacturer and the numeric id.
    fn detail(&self) -> Option<String> {
        // A nameless device is already titled by its id.
        let id = self.usb_id.as_deref().filter(|id| !self.name.contains(id));
        let parts: Vec<&str> = [self.vendor.as_deref(), id].into_iter().flatten().collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Third line: serial number and device node.
    fn technical(&self) -> Option<String> {
        let parts: Vec<String> = [
            self.serial
                .as_ref()
                .map(|s| rust_i18n::t!("usb.serial", serial = s).into_owned()),
            self.device_file.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// The user's decision for one device.
struct Grant {
    id: String,
    writable: bool,
}

/// `a(sa{sv})`: the granted devices with their access level.
fn results(grants: Vec<Grant>) -> Results {
    let devices: Vec<(String, Dict)> = grants
        .into_iter()
        .map(|g| {
            let mut access = Dict::new();
            access.insert(
                "writable".into(),
                Variant::from(g.writable).try_into().expect("a boolean"),
            );
            (g.id, access)
        })
        .collect();
    let mut results = Results::new();
    results.insert(
        "devices".into(),
        Variant::from(devices).try_into().expect("an array"),
    );
    results
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Usb")]
impl Portal {
    #[zbus(out_args("response", "results"))]
    async fn acquire_devices(
        &self,
        #[zbus(connection)] connection: &Connection,
        handle: OwnedObjectPath,
        parent_window: String,
        app_id: String,
        devices: Vec<RequestedDevice>,
        _options: Dict,
    ) -> (u32, Results) {
        let ui = self.ui.clone();
        let work = async move {
            let devices: Vec<Device> = devices.into_iter().map(Device::from_request).collect();
            if devices.is_empty() {
                return request::failed();
            }
            let requester = if app_id.is_empty() {
                None
            } else {
                Some(unblock(move || desktop::app_info(&app_id).name).await)
            };
            // Room for the header, the footer and each device's row, up to a limit.
            let height = (190.0 + 92.0 * devices.len() as f32).min(560.0);
            let grants = dialog::show(
                &ui,
                dialog::Options::new(
                    rust_i18n::t!("usb.window_title").into_owned(),
                    540.0,
                    height,
                )
                .resizable()
                .parent(&parent_window),
                move |reply, window, cx| Chooser::new(devices, requester, reply, window, cx),
            )
            .await;
            match grants {
                Ok(Some(grants)) if !grants.is_empty() => (request::SUCCESS, results(grants)),
                Ok(_) => (request::CANCELLED, results(Vec::new())),
                Err(e) => {
                    log::warn!("{e}");
                    request::failed()
                }
            }
        };
        request::run(connection, handle, work).await
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

// The dialog

struct Chooser {
    focus: FocusHandle,
    devices: Vec<Device>,
    /// Whether each device is ticked.
    selected: Vec<bool>,
    /// Whether each device gets read-write access; only ever true where the app asked.
    write: Vec<bool>,
    requester: Option<String>,
    scroll: ScrollHandle,
    reply: Reply<Vec<Grant>>,
}

impl Chooser {
    fn new(
        devices: Vec<Device>,
        requester: Option<String>,
        reply: Reply<Vec<Grant>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // Nothing is ticked and access is read-only until the user chooses otherwise: the
        // window can open while they are typing, so a stray key must never hand a device over.
        let selected = vec![false; devices.len()];
        let write = vec![false; devices.len()];
        Self {
            focus,
            devices,
            selected,
            write,
            requester,
            scroll: ScrollHandle::new(),
            reply,
        }
    }

    fn any_selected(&self) -> bool {
        self.selected.iter().any(|s| *s)
    }

    fn confirm(&mut self, window: &mut Window) {
        if !self.any_selected() {
            return;
        }
        let grants = self
            .devices
            .iter()
            .enumerate()
            .filter(|(i, _)| self.selected[*i])
            .map(|(i, d)| Grant {
                id: d.id.clone(),
                writable: self.write[i],
            })
            .collect();
        self.reply.send(grants, window);
    }

    fn subtitle(&self) -> SharedString {
        let one = self.devices.len() == 1;
        match (&self.requester, one) {
            (Some(app), true) => rust_i18n::t!("usb.subtitle_app_one", app = app),
            (Some(app), false) => rust_i18n::t!("usb.subtitle_app_other", app = app),
            (None, true) => rust_i18n::t!("usb.subtitle_one"),
            (None, false) => rust_i18n::t!("usb.subtitle_other"),
        }
        .into_owned()
        .into()
    }
}

impl Render for Chooser {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let rows = self.devices.iter().enumerate().map(|(i, device)| {
            let selected = self.selected[i];
            let write = self.write[i];
            let toggle = div()
                .id(("usb-device", i))
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_3()
                .cursor_pointer()
                .child(widgets::checkbox(("usb-check", i), selected, &t))
                .child(widgets::icon(
                    "usb-plug",
                    22.0,
                    widgets::row_muted(selected, &t),
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(widgets::row_fg(selected, &t))
                                .truncate()
                                .child(device.name.clone()),
                        )
                        .children(device.detail().map(|d| {
                            div()
                                .text_color(widgets::row_muted(selected, &t))
                                .truncate()
                                .map(widgets::small)
                                .child(d)
                        }))
                        .children(device.technical().map(|d| {
                            div()
                                .text_color(widgets::row_muted(selected, &t))
                                .truncate()
                                .map(widgets::small)
                                .child(d)
                        })),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected[i] = !this.selected[i];
                    cx.notify();
                }));
            let row_muted = widgets::row_muted(selected, &t);
            let access = if device.wants_write {
                let pill = |id: &'static str, label: String, active: bool, set_write: bool| {
                    div()
                        .id((id, i))
                        .px_2()
                        .h(px(24.0))
                        .flex()
                        .items_center()
                        .rounded_md()
                        .map(widgets::small)
                        .cursor_pointer()
                        .when(active, |d| d.bg(t.accent).text_color(t.accent_fg))
                        .when(!active, |d| d.text_color(row_muted))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.write[i] = set_write;
                            cx.notify();
                        }))
                };
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .p(px(2.0))
                    .rounded_md()
                    .bg(t.surface_2)
                    .child(pill(
                        "usb-ro",
                        rust_i18n::t!("usb.read_only").into_owned(),
                        !write,
                        false,
                    ))
                    .child(pill(
                        "usb-rw",
                        rust_i18n::t!("usb.read_write").into_owned(),
                        write,
                        true,
                    ))
            } else {
                div()
                    .flex()
                    .flex_none()
                    .map(widgets::small)
                    .text_color(row_muted)
                    .child(rust_i18n::t!("usb.read_only").into_owned())
            };
            widgets::row(("usb-row", i), selected, &t)
                .py_2()
                .child(toggle)
                .child(access)
        });

        let list = widgets::list_box(&t)
            .flex()
            .flex_col()
            .flex_initial()
            .min_h_0()
            .child(
                div()
                    .id("usb-devices")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows),
            );

        let warning = div()
            .flex()
            .items_start()
            .gap_2()
            .child(widgets::icon("shield-alert", 14.0, t.warning))
            .child(widgets::note(rust_i18n::t!("usb.warning").into_owned(), &t));

        let can_allow = self.any_selected();
        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, _| this.reply.cancel(window)))
            .child(dialog::header(
                Some(widgets::icon("usb-plug", 28.0, t.accent).into_any_element()),
                rust_i18n::t!("usb.title").into_owned(),
                Some(self.subtitle()),
                &t,
            ))
            .child(dialog::body().child(list).child(warning))
            .child(
                dialog::footer(&t)
                    .child(
                        widgets::button(
                            "deny",
                            rust_i18n::t!("usb.deny").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "allow",
                            rust_i18n::t!("usb.allow").into_owned(),
                            Kind::Primary,
                            !can_allow,
                            &t,
                        )
                        .when(can_allow, |b| {
                            b.on_click(cx.listener(|this, _, window, _| this.confirm(window)))
                        }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> OwnedVariant {
        Variant::from(s.to_string()).try_into().unwrap()
    }

    fn properties(pairs: &[(&str, &str)]) -> OwnedVariant {
        let map: Dict = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), text(v)))
            .collect();
        Variant::from(map).try_into().unwrap()
    }

    fn requested(id: &str, props: &[(&str, &str)], writable: bool) -> RequestedDevice {
        let mut info = Dict::new();
        info.insert("device-file".into(), text("/dev/bus/usb/001/004"));
        info.insert("properties".into(), properties(props));
        let mut access = Dict::new();
        access.insert(
            "writable".into(),
            Variant::from(writable).try_into().unwrap(),
        );
        (id.to_string(), info, access)
    }

    #[test]
    fn udev_escapes_are_decoded() {
        assert_eq!(decode_udev("Logitech\\x20Inc."), "Logitech Inc.");
        assert_eq!(decode_udev("plain"), "plain");
        assert_eq!(decode_udev("bad\\xZZ"), "bad\\xZZ");
        assert_eq!(decode_udev("caf\\xc3\\xa9"), "café");
        assert_eq!(decode_udev("end\\x2"), "end\\x2");
    }

    #[test]
    fn device_prefers_the_hardware_database_names() {
        let device = Device::from_request(requested(
            "a1",
            &[
                ("ID_MODEL_FROM_DATABASE", "Unifying Receiver"),
                ("ID_MODEL_ENC", "USB\\x20Receiver"),
                ("ID_VENDOR_ENC", "Logitech\\x2c\\x20Inc."),
                ("ID_VENDOR_ID", "046d"),
                ("ID_MODEL_ID", "c52b"),
                ("ID_SERIAL_SHORT", "XYZ"),
            ],
            true,
        ));
        assert_eq!(device.name, "Unifying Receiver");
        assert_eq!(device.vendor.as_deref(), Some("Logitech, Inc."));
        assert_eq!(
            device.detail().as_deref(),
            Some("Logitech, Inc. · 046d:c52b")
        );
        assert_eq!(
            device.technical().as_deref(),
            Some("Serial XYZ · /dev/bus/usb/001/004")
        );
        assert!(device.wants_write);
    }

    #[test]
    fn unnamed_device_falls_back_to_ids_then_generic() {
        let by_id = Device::from_request(requested(
            "a",
            &[("ID_VENDOR_ID", "1d50"), ("ID_MODEL_ID", "6018")],
            false,
        ));
        assert_eq!(by_id.name, "USB device 1d50:6018");
        assert!(!by_id.wants_write);
        let bare = Device::from_request(requested("b", &[], false));
        assert_eq!(bare.name, "USB device");
        assert_eq!(bare.detail(), None);
    }

    #[test]
    fn results_carry_the_access_level_per_device() {
        let results = results(vec![
            Grant {
                id: "a".into(),
                writable: true,
            },
            Grant {
                id: "b".into(),
                writable: false,
            },
        ]);
        let devices: Vec<(String, Dict)> =
            results["devices"].try_clone().unwrap().try_into().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].0, "a");
        assert_eq!(boolean(&devices[0].1, "writable"), Some(true));
        assert_eq!(boolean(&devices[1].1, "writable"), Some(false));
    }
}
