//! What `restore_data` holds: the monitors and windows of a selection, named by what
//! identifies them, and the remote-desktop permissions given with them. The frontend keeps
//! the data; a later `Start` with it skips the dialog when every source still exists.
//!
//! The layout is the same for every backend, so data written under one compositor stays
//! valid under it: a monitor is remembered by an opaque key (the display identity niri
//! reports, or the connector where the compositor reports nothing more) and a window by its
//! app id and title.

use zbus::{Array, OwnedVariant, Structure, Variant, zvariant::Type};

use super::{
    MONITOR, Monitor, RESTORE_PROVIDER, RESTORE_VERSION, Source, Toplevel, VIRTUAL, WINDOW,
    WindowId, session::Selection,
};

/// A source as remembered between sessions. A monitor is named by `key`: its display
/// identity (vendor, product, serial) where the compositor tells it, else its connector.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Saved {
    Monitor { key: String },
    Window { app_id: String, title: String },
    Virtual,
}

impl Saved {
    fn of(source: &Source) -> Self {
        match source {
            Source::Monitor(m) => Saved::Monitor { key: m.key.clone() },
            Source::Window(w) => Saved::Window {
                app_id: w.app_id.clone(),
                title: w.title.clone(),
            },
            Source::Virtual => Saved::Virtual,
        }
    }
}

/// What a remembered selection holds: the devices of a remote-desktop session (none for a
/// plain screen cast), whether the user shared the clipboard, and the sources.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Restored {
    pub devices: u32,
    pub clipboard: bool,
    pub sources: Vec<Saved>,
}

/// `a(uuss)` of (stream id, source type, first and second remembered string).
fn sources_array(sources: &[Source]) -> zbus::Result<Array<'static>> {
    let element = <(u32, u32, String, String)>::SIGNATURE;
    let mut streams = Array::new(element);
    for (id, source) in sources.iter().enumerate() {
        let (a, b) = match Saved::of(source) {
            Saved::Monitor { key } => (key, String::new()),
            Saved::Window { app_id, title } => (app_id, title),
            Saved::Virtual => (String::new(), String::new()),
        };
        let stream = Structure::from((id as u32, source.kind(), a, b));
        streams.append(Variant::Structure(stream))?;
    }
    Ok(streams)
}

/// Reads what [`sources_array`] wrote.
fn saved_sources(streams: &Array<'_>) -> Option<Vec<Saved>> {
    streams
        .iter()
        .map(|stream| {
            let Variant::Structure(stream) = stream else {
                return None;
            };
            let [_, kind, a, b] = stream.fields() else {
                return None;
            };
            let a = a.downcast_ref::<&str>().ok()?.to_string();
            let b = b.downcast_ref::<&str>().ok()?.to_string();
            match kind.downcast_ref::<u32>().ok()? {
                MONITOR => Some(Saved::Monitor { key: a }),
                WINDOW => Some(Saved::Window {
                    app_id: a,
                    title: b,
                }),
                VIRTUAL => Some(Saved::Virtual),
                _ => None,
            }
        })
        .collect()
}

/// `restore_data` as `(suv)`: provider, layout version, and the payload: `a(uuss)` of the
/// sources for a screen cast, `(ua(uuss)b)` of the device types, the sources and whether the
/// clipboard was shared for a remote-desktop session (`devices` other than 0). The `b` is
/// missing from what earlier versions wrote, which reads as not shared.
pub(crate) fn encode_restore(
    devices: u32,
    clipboard: bool,
    sources: &[Source],
) -> zbus::Result<OwnedVariant> {
    let streams = Variant::Array(sources_array(sources)?);
    let payload = if devices == 0 {
        streams
    } else {
        Variant::Structure(
            Structure::builder()
                .add_field(devices)
                .append_field(streams)
                .add_field(clipboard)
                .build()?,
        )
    };
    let data = Structure::builder()
        .add_field(RESTORE_PROVIDER.to_string())
        .add_field(RESTORE_VERSION)
        .append_field(Variant::Variant(Box::new(payload)))
        .build()?;
    Variant::Structure(data).try_into()
}

/// Reads what [`encode_restore`] wrote; `None` for other providers, versions or shapes.
pub(crate) fn decode_restore(data: &OwnedVariant) -> Option<Restored> {
    let Variant::Structure(data) = Variant::from(data.try_clone().ok()?) else {
        return None;
    };
    let [provider, version, payload] = data.fields() else {
        return None;
    };
    if provider.downcast_ref::<&str>().ok()? != RESTORE_PROVIDER
        || version.downcast_ref::<u32>().ok()? != RESTORE_VERSION
    {
        return None;
    }
    let Variant::Variant(payload) = payload else {
        return None;
    };
    match &**payload {
        Variant::Array(streams) => Some(Restored {
            devices: 0,
            clipboard: false,
            sources: saved_sources(streams)?,
        }),
        Variant::Structure(remote) => {
            let (devices, streams, clipboard) = match remote.fields() {
                [devices, Variant::Array(streams)] => (devices, streams, false),
                [devices, Variant::Array(streams), clipboard] => {
                    (devices, streams, clipboard.downcast_ref::<bool>().ok()?)
                }
                _ => return None,
            };
            Some(Restored {
                devices: devices.downcast_ref::<u32>().ok()?,
                clipboard,
                sources: saved_sources(streams)?,
            })
        }
        _ => None,
    }
}

/// Number of edits that turn `a` into `b`.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(up + 1);
            diagonal = up;
        }
    }
    row[b.len()]
}

/// The open window that stands for a remembered one: same app, and the closest title.
/// Titles change all the time (tabs, documents), so a title that moved far still counts
/// when it is the app's only window.
fn find_window<'a>(
    app_id: &str,
    title: &str,
    windows: &'a [Toplevel],
    taken: &[WindowId],
) -> Option<&'a Toplevel> {
    let candidates: Vec<&Toplevel> = windows
        .iter()
        .filter(|w| w.app_id == app_id && !taken.contains(&w.id))
        .collect();
    let best = candidates
        .iter()
        .min_by_key(|w| distance(&w.title, title))
        .copied()?;
    let close = distance(&best.title, title) <= title.chars().count() / 2;
    (close || candidates.len() == 1).then_some(best)
}

/// The sources a remembered selection stands for now; `None` when any is gone or cannot be
/// told apart from another monitor, or the request no longer allows it, so the user is asked
/// again.
fn resolve(
    saved: &[Saved],
    select: &Selection,
    monitors: &[Monitor],
    windows: &[Toplevel],
) -> Option<Vec<Source>> {
    if saved.is_empty() || (!select.multiple && saved.len() > 1) {
        return None;
    }
    let mut sources = Vec::new();
    let mut taken = Vec::new();
    for item in saved {
        let source = match item {
            Saved::Monitor { key } if select.types & MONITOR != 0 => {
                // Identical monitors can report one identity: guessing would share the
                // wrong screen without asking.
                let mut matches = monitors.iter().filter(|m| &m.key == key);
                let monitor = matches.next()?;
                if matches.next().is_some() {
                    return None;
                }
                Source::Monitor(monitor.clone())
            }
            Saved::Window { app_id, title } if select.types & WINDOW != 0 => {
                let window = find_window(app_id, title, windows, &taken)?;
                taken.push(window.id.clone());
                Source::Window(window.clone())
            }
            Saved::Virtual if select.types & VIRTUAL != 0 => Source::Virtual,
            _ => return None,
        };
        sources.push(source);
    }
    Some(sources)
}

/// The sources a remembered selection stands for now, for a request of `devices` and, when
/// it asked for sources, `select`; `None` when the user has to be asked again. Remembered
/// devices must cover the ones requested: permissions the user has since withdrawn (or never
/// gave to this app) are not granted behind their back.
pub(super) fn restore(
    saved: &Restored,
    devices: u32,
    select: Option<&Selection>,
    monitors: &[Monitor],
    windows: &[Toplevel],
) -> Option<Vec<Source>> {
    if devices & !saved.devices != 0 {
        return None;
    }
    match select {
        None => Some(Vec::new()),
        Some(select) => resolve(&saved.sources, select, monitors, windows),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portals::{
        remote_desktop::{KEYBOARD, POINTER},
        screencast::CURSOR_HIDDEN,
    };

    fn monitor(connector: &str, key: &str) -> Monitor {
        Monitor {
            connector: connector.into(),
            key: key.into(),
            name: connector.into(),
            detail: connector.into(),
        }
    }

    fn window(id: u64, app_id: &str, title: &str) -> Toplevel {
        Toplevel {
            id: WindowId::Mutter(id),
            app_id: app_id.into(),
            title: title.into(),
        }
    }

    fn selection(types: u32, multiple: bool) -> Selection {
        Selection {
            types,
            multiple,
            cursor_mode: CURSOR_HIDDEN,
        }
    }

    #[test]
    fn restore_data_survives_encoding() {
        let sources = vec![
            Source::Monitor(monitor("eDP-1", "BOE 0x0A85 eDP-1")),
            Source::Window(window(7, "org.mozilla.firefox", "Inbox — Mozilla Firefox")),
            Source::Virtual,
        ];
        let data = encode_restore(0, false, &sources).expect("encodes");
        assert_eq!(
            decode_restore(&data),
            Some(Restored {
                devices: 0,
                clipboard: false,
                sources: saved_sources_of(&sources),
            })
        );
    }

    fn saved_sources_of(sources: &[Source]) -> Vec<Saved> {
        sources.iter().map(Saved::of).collect()
    }

    #[test]
    fn remote_desktop_restore_data_keeps_the_devices() {
        let sources = vec![
            Source::Monitor(monitor("DP-2", "DEL 0x1234 SN1")),
            Source::Window(window(3, "term", "work")),
        ];
        let data = encode_restore(KEYBOARD | POINTER, true, &sources).expect("encodes");
        assert_eq!(
            decode_restore(&data),
            Some(Restored {
                devices: KEYBOARD | POINTER,
                clipboard: true,
                sources: vec![
                    Saved::Monitor {
                        key: "DEL 0x1234 SN1".into()
                    },
                    Saved::Window {
                        app_id: "term".into(),
                        title: "work".into()
                    },
                ],
            })
        );
        // Without sources: a session that only injects input.
        let data = encode_restore(POINTER, false, &[]).expect("encodes");
        assert_eq!(
            decode_restore(&data),
            Some(Restored {
                devices: POINTER,
                clipboard: false,
                sources: Vec::new(),
            })
        );
    }

    #[test]
    fn restore_data_from_before_the_clipboard_reads_as_not_shared() {
        let old: OwnedVariant = Variant::Structure(
            Structure::builder()
                .add_field(RESTORE_PROVIDER.to_string())
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::Structure(
                    Structure::builder()
                        .add_field(POINTER)
                        .append_field(Variant::Array(sources_array(&[]).expect("an array")))
                        .build()
                        .expect("a structure"),
                ))))
                .build()
                .expect("a structure"),
        )
        .try_into()
        .expect("owned");
        assert_eq!(
            decode_restore(&old),
            Some(Restored {
                devices: POINTER,
                clipboard: false,
                sources: Vec::new(),
            })
        );
    }

    #[test]
    fn remembered_devices_must_cover_the_ones_requested() {
        let monitors = [monitor("eDP-1", "k")];
        let saved = Restored {
            devices: POINTER,
            clipboard: false,
            sources: vec![Saved::Monitor { key: "k".into() }],
        };
        let select = selection(MONITOR, false);
        assert_eq!(
            restore(&saved, POINTER, Some(&select), &monitors, &[]),
            Some(vec![Source::Monitor(monitors[0].clone())])
        );
        // The app now also wants the keyboard: ask again.
        assert_eq!(
            restore(&saved, KEYBOARD | POINTER, Some(&select), &monitors, &[]),
            None
        );
        // Asking for less than was granted is fine.
        let both = Restored {
            devices: KEYBOARD | POINTER,
            ..saved.clone()
        };
        assert!(restore(&both, POINTER, Some(&select), &monitors, &[]).is_some());
    }

    #[test]
    fn a_session_without_sources_restores_with_none() {
        let saved = Restored {
            devices: KEYBOARD,
            clipboard: false,
            sources: vec![Saved::Monitor { key: "gone".into() }],
        };
        assert_eq!(restore(&saved, KEYBOARD, None, &[], &[]), Some(Vec::new()));
    }

    #[test]
    fn restore_data_of_another_backend_is_ignored() {
        let foreign: OwnedVariant = Variant::Structure(
            Structure::builder()
                .add_field("GNOME".to_string())
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::U32(1))))
                .build()
                .expect("a structure"),
        )
        .try_into()
        .expect("owned");
        assert_eq!(decode_restore(&foreign), None);
    }

    #[test]
    fn a_monitor_is_found_by_identity_not_port() {
        let monitors = [
            monitor("DP-2", "DEL 0x1234 SN1"),
            monitor("eDP-1", "BOE 0x0A85 x"),
        ];
        let saved = [Saved::Monitor {
            key: "DEL 0x1234 SN1".into(),
        }];
        let resolved = resolve(&saved, &selection(MONITOR, false), &monitors, &[]);
        assert_eq!(resolved, Some(vec![Source::Monitor(monitors[0].clone())]));
    }

    #[test]
    fn monitors_sharing_an_identity_mean_asking_again() {
        let monitors = [monitor("DP-1", "k"), monitor("DP-2", "k")];
        let saved = [Saved::Monitor { key: "k".into() }];
        assert_eq!(
            resolve(&saved, &selection(MONITOR, false), &monitors, &[]),
            None
        );
    }

    #[test]
    fn a_missing_monitor_means_asking_again() {
        let saved = [Saved::Monitor { key: "gone".into() }];
        let monitors = [monitor("eDP-1", "BOE 0x0A85 x")];
        assert_eq!(
            resolve(&saved, &selection(MONITOR, false), &monitors, &[]),
            None
        );
    }

    #[test]
    fn restoring_respects_what_the_request_allows() {
        let monitors = [monitor("eDP-1", "k")];
        let windows = [window(1, "a", "t")];
        let saved_monitor = [Saved::Monitor { key: "k".into() }];
        let saved_window = [Saved::Window {
            app_id: "a".into(),
            title: "t".into(),
        }];
        assert_eq!(
            resolve(
                &saved_monitor,
                &selection(WINDOW, false),
                &monitors,
                &windows
            ),
            None
        );
        assert_eq!(
            resolve(
                &saved_window,
                &selection(MONITOR, false),
                &monitors,
                &windows
            ),
            None
        );
        let two = [saved_monitor[0].clone(), saved_window[0].clone()];
        assert_eq!(
            resolve(
                &two,
                &selection(MONITOR | WINDOW, false),
                &monitors,
                &windows
            ),
            None
        );
        assert!(
            resolve(
                &two,
                &selection(MONITOR | WINDOW, true),
                &monitors,
                &windows
            )
            .is_some()
        );
    }

    #[test]
    fn a_window_is_found_by_app_and_closest_title() {
        let windows = [
            window(1, "term", "build"),
            window(2, "term", "editing notes.md"),
            window(3, "other", "editing notes.md"),
        ];
        let saved = [Saved::Window {
            app_id: "term".into(),
            title: "editing notes.txt".into(),
        }];
        let resolved = resolve(&saved, &selection(WINDOW, false), &[], &windows);
        assert_eq!(resolved, Some(vec![Source::Window(windows[1].clone())]));
    }

    #[test]
    fn a_far_title_only_counts_for_the_apps_sole_window() {
        let saved = [Saved::Window {
            app_id: "browser".into(),
            title: "Inbox".into(),
        }];
        let sole = [window(1, "browser", "Completely different page")];
        assert!(resolve(&saved, &selection(WINDOW, false), &[], &sole).is_some());
        let two = [
            window(1, "browser", "Completely different page"),
            window(2, "browser", "Another unrelated tab"),
        ];
        assert_eq!(resolve(&saved, &selection(WINDOW, false), &[], &two), None);
    }

    #[test]
    fn one_window_is_never_restored_twice() {
        let windows = [window(1, "term", "work")];
        let saved = [
            Saved::Window {
                app_id: "term".into(),
                title: "work".into(),
            },
            Saved::Window {
                app_id: "term".into(),
                title: "work".into(),
            },
        ];
        assert_eq!(
            resolve(&saved, &selection(WINDOW, true), &[], &windows),
            None
        );
    }

    /// A token as it was written before windows had more than a niri id: a monitor named by
    /// its display identity, a window by app id and title, in `a(uuss)`.
    fn token_of_niri_days() -> OwnedVariant {
        let stream = |id: u32, kind: u32, a: &str, b: &str| {
            Variant::Structure(Structure::from((id, kind, a.to_string(), b.to_string())))
        };
        let mut streams = Array::new(<(u32, u32, String, String)>::SIGNATURE);
        streams
            .append(stream(0, MONITOR, "BOE 0x0A85 eDP-1", ""))
            .expect("appends");
        streams
            .append(stream(1, WINDOW, "org.mozilla.firefox", "Inbox"))
            .expect("appends");
        Variant::Structure(
            Structure::builder()
                .add_field(RESTORE_PROVIDER.to_string())
                .add_field(RESTORE_VERSION)
                .append_field(Variant::Variant(Box::new(Variant::Array(streams))))
                .build()
                .expect("a structure"),
        )
        .try_into()
        .expect("owned")
    }

    #[test]
    fn a_token_from_before_the_wayland_backend_still_decodes_and_restores_on_niri() {
        let restored = decode_restore(&token_of_niri_days()).expect("decodes");
        assert_eq!(
            restored.sources,
            [
                Saved::Monitor {
                    key: "BOE 0x0A85 eDP-1".into()
                },
                Saved::Window {
                    app_id: "org.mozilla.firefox".into(),
                    title: "Inbox".into()
                },
            ]
        );
        let monitors = [monitor("eDP-1", "BOE 0x0A85 eDP-1")];
        let windows = [window(9, "org.mozilla.firefox", "Inbox")];
        let sources = restore(
            &restored,
            0,
            Some(&selection(MONITOR | WINDOW, true)),
            &monitors,
            &windows,
        );
        assert_eq!(
            sources,
            Some(vec![
                Source::Monitor(monitors[0].clone()),
                Source::Window(windows[0].clone()),
            ])
        );
    }

    #[test]
    fn a_wayland_selection_survives_a_round_trip_and_finds_its_sources_again() {
        let foreign = |identifier: &str, title: &str| Toplevel {
            id: WindowId::Foreign(identifier.into()),
            app_id: "foot".into(),
            title: title.into(),
        };
        let before = vec![
            Source::Monitor(monitor("DP-1", "DP-1")),
            Source::Window(foreign("old-handle", "build")),
        ];
        let data = encode_restore(POINTER, true, &before).expect("encodes");
        let restored = decode_restore(&data).expect("decodes");
        // The identifier changed with the new session; the monitor moved in the layout.
        let monitors = [monitor("DP-1", "DP-1"), monitor("DP-2", "DP-2")];
        let windows = [foreign("new-handle", "build"), foreign("other", "notes")];
        let after = restore(
            &restored,
            POINTER,
            Some(&selection(MONITOR | WINDOW, true)),
            &monitors,
            &windows,
        );
        assert_eq!(
            after,
            Some(vec![
                Source::Monitor(monitors[0].clone()),
                Source::Window(windows[0].clone()),
            ])
        );
    }

    #[test]
    fn a_niri_token_asks_again_on_a_compositor_that_names_monitors_by_connector() {
        let restored = decode_restore(&token_of_niri_days()).expect("decodes");
        let monitors = [monitor("eDP-1", "eDP-1")];
        let select = selection(MONITOR, false);
        let only_monitor = Restored {
            sources: restored.sources[..1].to_vec(),
            ..restored
        };
        assert_eq!(
            restore(&only_monitor, 0, Some(&select), &monitors, &[]),
            None
        );
    }

    #[test]
    fn windows_of_two_backends_are_never_taken_for_each_other() {
        let mutter = window(1, "foot", "build");
        let foreign = Toplevel {
            id: WindowId::Foreign("1".into()),
            ..mutter.clone()
        };
        assert_ne!(mutter.id, foreign.id);
        let taken = [mutter.id.clone()];
        let windows = [mutter, foreign.clone()];
        assert_eq!(
            find_window("foot", "build", &windows, &taken),
            Some(&foreign)
        );
    }
}
