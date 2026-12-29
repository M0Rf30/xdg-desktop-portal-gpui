# Compositors

What each portal uses on each compositor. Back to the [project README](../../README.md).

| Portal | niri | sway | Hyprland | Other wlroots-style compositors |
|---|---|---|---|---|
| ScreenCast | GNOME screen cast API (monitors, windows, virtual monitor, cursor metadata) | screen capture protocols + own PipeWire stream (monitors; windows where `ext-image-copy-capture` captures toplevels) | as sway | as sway |
| Screenshot | niri IPC and GNOME screenshot API | capture protocols: screen, area, window, active window | as sway | screen, area, window (active window needs `zwlr_foreign_toplevel_manager_v1`) |
| PickColor | niri's picker | overlay over a capture | as sway | as sway |
| GlobalShortcuts | binds in a file niri includes | runtime `bindsym` over sway IPC, press and release | runtime binds over Hyprland IPC (Lua `hl.bind` from 0.55, `keyword bind`/`bindr` before), press and release | not available (session creation fails, apps fall back) |
| Background (app states) | niri IPC | sway IPC | Hyprland IPC | `zwlr_foreign_toplevel_manager_v1` |
| RemoteDesktop | virtual keyboard/pointer protocols, EIS; window streams mapped through niri IPC | the same; window streams mapped through sway's tree | the same; window streams mapped through `j/clients` | keyboard and pointer, monitor streams only |
| InputCapture | pointer barriers as 1-pixel `zwlr_layer_shell_v1` strips at the screen edges, a `zwp_pointer_constraints_v1` lock and `zwp_relative_pointer_manager_v1` while captured; keyboard and pointer served to the app over EIS | as niri (tested on a headless sway) | as niri | as niri, where the three protocols exist |
| Inhibit (idle) | `org.freedesktop.ScreenSaver` | `zwp_idle_inhibitor_v1` + logind `idle` lock | as sway | as sway |
| Wallpaper | Mandara | `output * bg`, or awww/swww | hyprpaper, or awww/swww | configured command, awww/swww, Plasma, GNOME, Cinnamon |
| Settings | Mandara, GTK and KDE settings files, config file | GTK and KDE settings files, config file | as sway | as sway |

Everything else (AppChooser, Access, Account, Clipboard, DynamicLauncher, Email, FileChooser,
Lockdown, Notification, Print, Secret, Usb) works the same everywhere. The compositor is recognised by
`$NIRI_SOCKET`, `$HYPRLAND_INSTANCE_SIGNATURE` or `$SWAYSOCK` (else their sockets in
`$XDG_RUNTIME_DIR`), then `$XDG_CURRENT_DESKTOP`; the session must export these to the systemd
user manager, as `niri-session`, sway's `50-systemd-user.conf` and `uwsm` do.

Every interface is described in [interfaces](interfaces.md).

## Setup per compositor

### niri

For GlobalShortcuts, include the portal's binds at the top of niri's config, before your own
`binds`: niri lets the later of two binds on a key win, so yours are never silently replaced.

```kdl
include optional=true "~/.config/xdg-desktop-portal-gpui/niri-shortcuts.kdl"
```

niri up to 26.04 has no release binds, so there `Deactivated` follows `Activated` at once;
later versions report the real release.

### sway and Hyprland

GlobalShortcuts needs no setup: the binds are added at run time and added again after a config
reload. A key that one of your own binds uses is refused, so a portal bind never shadows yours
(on sway, only the binds of the config files are known: one added later with `swaymsg` is not).
App and shortcut ids that are not plain `[A-Za-z0-9._-]` reach the bind's command hex-encoded,
so they cannot inject commands.

## Dialog windows

The dialogs are toplevel windows with the app id `xdg-desktop-portal-gpui`. When the app passes
its window (`wayland:` handle), the dialog is made its child through `xdg-foreign`, and
compositors that implement it (niri, sway, Hyprland) keep it over the app; sway floats it
centred on the parent. Some apps pass no window, so add a window rule as well:

```kdl
// niri
window-rule {
    match app-id="^xdg-desktop-portal-gpui$"
    open-floating true
    open-focused true
}
```

```
# sway
for_window [app_id="^xdg-desktop-portal-gpui$"] floating enable
```

```
# Hyprland
windowrule = float, class:^(xdg-desktop-portal-gpui)$
```
