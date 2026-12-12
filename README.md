# xdg-desktop-portal-gpui

An [xdg-desktop-portal](https://flatpak.github.io/xdg-desktop-portal/) backend whose dialogs are
drawn with [GPUI](https://github.com/zed-industries/gpui): no GTK, no Qt. It started on niri with
the Mandara shell and runs on any Wayland compositor: what a compositor's own IPC does best is
used where it exists (niri, sway, Hyprland), and standard Wayland protocols cover the rest.

The dialogs take their look from [Zed](https://zed.dev)'s One Dark and One Light themes and follow
the desktop's colour scheme, accent colour, contrast, font and text scale; with Mandara they use
its palette.

<table>
  <tr>
    <td><img src="docs/app-chooser.png" alt="The app chooser, dark"></td>
    <td><img src="docs/app-chooser-light.png" alt="The app chooser, light"></td>
  </tr>
  <tr>
    <td><img src="docs/file-chooser.png" alt="The file chooser"></td>
    <td><img src="docs/screencast.png" alt="Choosing what to share for a screen cast"></td>
  </tr>
  <tr>
    <td><img src="docs/print.png" alt="The print dialog"></td>
    <td><img src="docs/global-shortcuts.png" alt="Setting up global shortcuts"></td>
  </tr>
  <tr>
    <td><img src="docs/screenshot.png" alt="The interactive screenshot dialog"></td>
    <td><img src="docs/input-capture.png" alt="Allowing input capture"></td>
  </tr>
</table>

## Compositors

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
Lockdown, Notification, Print, Usb) works the same everywhere. The compositor is recognised by
`$NIRI_SOCKET`, `$HYPRLAND_INSTANCE_SIGNATURE` or `$SWAYSOCK` (else their sockets in
`$XDG_RUNTIME_DIR`), then `$XDG_CURRENT_DESKTOP`; the session must export these to the systemd
user manager, as `niri-session`, sway's `50-systemd-user.conf` and `uwsm` do.

## Interfaces

| Interface | How |
|---|---|
| AppChooser | Dialog with search and "Always use for this type" (`~/.config/mimeapps.list`). It also makes the frontend export **OpenURI**, so sandboxed apps can open files and folders |
| Access | Permission dialog with the requested choices (checkboxes, radio groups) |
| Account | Name, username and picture (AccountsService, `~/.face`), editable before sharing |
| Background | Running/focused apps from the compositor (see above); a dialog when an app keeps running in the background; autostart files |
| Clipboard | Clipboard sharing for remote desktop sessions over `ext_data_control_v1` (or `zwlr_data_control_v1`), asked for in the remote desktop dialog. The primary selection is not shared |
| DynamicLauncher | Confirmation dialog with icon and editable name |
| Email | Builds a `mailto:` URI and opens the default mail client (Thunderbird gets `-compose` so attachments work); terminal mail clients open in the user's terminal, D-Bus activatable ones over D-Bus |
| FileChooser | Open, save and save-files dialog: places (XDG folders, GTK bookmarks, volumes), path bar and location entry with completion, sortable list with type-ahead, glob and MIME filters, choices, overwrite confirmation |
| GlobalShortcuts | Key-capture dialog, remembered per app; binds the compositor refuses (or that would shadow the user's own) are rolled back. See below |
| Inhibit | Idle through `org.freedesktop.ScreenSaver` when the session has one, else a Wayland idle inhibitor plus a logind `idle` lock; suspend and logout through logind locks; session monitor with query-end |
| InputCapture | Version 2: `CreateSession2` makes the session and `Start` asks which of the keyboard and pointer to allow (no dialog when the `restore_data` of an earlier session covers the request; `persist_mode` returns it; version 1 `CreateSession` still asks and starts at once). Barriers on the edges of the monitors, as zones from `xdg-output`: crossing one captures them and `ConnectToEIS` hands the app an EIS receiver connection that carries them, until the app releases. `Activated` and `Deactivated` are emitted for what the compositor does, not for the app's own `Release`, `Disable` or `Close`; a change of the monitors ends a capture, disables the session (`Disabled`) and emits `ZonesChanged`. Barriers cost a one-pixel strip along the edge that takes clicks while the session is enabled; the cursor goes back to where the app says by hint and by a virtual pointer where the compositor ignores the hint. No touch |
| Lockdown | `disable-*` flags from the config file |
| Notification | Forwarded to the `org.freedesktop.Notifications` server, with buttons, inline reply, icons and sounds; `markup-body` is reduced to the tags the spec allows |
| Print | Printer dialog over CUPS (`lp`, `lpstat`, `lpoptions`), plus "Print to file" |
| RemoteDesktop | Keyboard and pointer through `zwp_virtual_keyboard_v1` and `zwlr_virtual_pointer_v1`, with the compositor's keymap; one dialog for the devices, the shared screens or windows and the clipboard, with restore tokens; `ConnectToEIS` serves the same devices over EIS. The monitor layout comes from `xdg-output`. No touch: the protocols cannot inject it |
| ScreenCast | Screen/window picker with restore tokens and `pipewire-serial` (version 6). With the GNOME screen cast API on the bus (niri, GNOME) it drives that; elsewhere it captures through `ext-image-copy-capture-v1` (or `zwlr_screencopy_manager_v1` for monitors) and serves its own PipeWire node |
| Screenshot | Screen, picked or active window, an area through a selection overlay; interactive dialog (target, pointer, delay) and PickColor. See the compositor table |
| Settings | `org.freedesktop.appearance` from the config file, Mandara, or the GTK/KDE settings files; Mandara's colours as `io.github.m0rf30.Palette`; fonts, themes, text scale and cursor as `org.gnome.desktop.interface`, plus any extra namespaces |
| Usb | Device permission dialog with read-only/read-write choice |
| Wallpaper | Preview dialog; applied through the configured command or what the session offers (see the config file) |

On niri, window and multi-monitor screen shots taken through its IPC also land in the clipboard,
as every niri screenshot does.

## Install

From a release archive, or after `just build-release`:

```sh
sudo just install
```

It installs `/usr/lib/xdg-desktop-portal-gpui`, the portal descriptor `gpui.portal`, the D-Bus
activation file and the systemd user unit. Arch users can install
`xdg-desktop-portal-gpui-bin` or `xdg-desktop-portal-gpui-git` from the AUR. It needs
libpipewire at run time.

Then route the portals to it in `~/.config/xdg-desktop-portal/<desktop>-portals.conf`, where
`<desktop>` is the lowercase `XDG_CURRENT_DESKTOP` (`niri`, `sway`, `hyprland`, …), or in
`portals.conf` for every desktop:

```ini
[preferred]
default=gpui;
org.freedesktop.impl.portal.Secret=oo7-portal;
```

(add `org.freedesktop.impl.portal.FileChooser=skwir;` to keep another file chooser) and restart
the frontend: `systemctl --user restart xdg-desktop-portal`. sway and Hyprland ship their own
`*-portals.conf` that point at -wlr / -hyprland: the file in your home overrides it.

### niri

For GlobalShortcuts, include the portal's binds at the end of niri's config, so they don't
silently override your own:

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

### Dialog windows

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

## Configuration

`$XDG_CONFIG_HOME/xdg-desktop-portal-gpui/config.toml`, reloaded when it changes. Every key is
optional; see [`data/config.toml`](data/config.toml) for the commented example.

Each `org.freedesktop.appearance` value comes from the first source that has one: the config
file, then Mandara (`follow-mandara`), then GTK's `settings.ini` and KDE's `kdeglobals`
(`follow-desktop`), then "no preference". With `follow-desktop` on, `org.gnome.desktop.interface`
also gets `gtk-theme`, `icon-theme`, `font-name`, `cursor-theme` and `cursor-size` from the GTK
settings files.

While `follow-mandara` is on, the Settings portal also publishes, live, when Mandara's files change:

- `io.github.m0rf30.Palette`: `bg`, `fg`, `panel`, `surface`, `surface-raised`, `titlebar`,
  `border`, `accent`, `accent-fg`, `success`, `warning`, `error` (and `name`) as `#rrggbb` or
  `#rrggbbaa` strings, from `~/.config/gtk-4.0/mandara-colors.css`.
- `org.gnome.desktop.interface`: `text-scaling-factor`, `font-name`, `monospace-font-name` from
  Mandara's `[typography]`, and `cursor-theme`, `cursor-size` from `[compositor.input.cursor]`.

Keys under `[settings."<namespace>"]` override these one by one.

The Wallpaper portal applies a picture through `[wallpaper] command` when set, then Mandara,
then awww/swww, sway, Hyprland's hyprpaper, Plasma, GNOME or Cinnamon. The lock screen picture
is only set through `lock-command` or Mandara.

## Languages

The dialogs are translated into Arabic, Basque, Belarusian, Bulgarian, Catalan, Chinese
(Simplified and Traditional), Croatian, Czech, Danish, Dutch, English (US and British), Finnish,
French, Galician, Georgian, German, Greek, Hebrew, Hindi, Hungarian, Indonesian, Italian,
Japanese, Korean, Latvian, Lithuanian, Norwegian Bokmål, Occitan, Persian, Polish, Portuguese
(European and Brazilian), Romanian, Russian, Serbian (Cyrillic and Latin), Slovak, Slovenian,
Spanish, Swedish, Thai, Turkish and Ukrainian. Arabic, Hebrew and Persian are laid out right to
left.

The language is chosen the way gettext programs choose it: `LANGUAGE` (a colon-separated list,
ignored when the locale is `C` or `POSIX`), else `LC_ALL`, `LC_MESSAGES`, `LANG`. Regional
variants fall back to the language (`pt_PT` to `pt`, `de_AT` to `de`); `sr@latin` is Serbian in
Latin script, `zh_TW` and `zh_HK` Traditional Chinese, `nn` and `no` Bokmål, `en_AU` British
English. Anything else is English. Text in a script the UI font lacks (CJK, Arabic, Thai, …)
needs a font that has it, such as Noto, installed on the system.

To add or fix a translation, edit `locales/<portal>/<language>.yml`. `en.yml` is the source:
copy it once per portal directory to a file named after the BCP 47 tag (`pt-BR.yml`,
`sr-Latn.yml`), keep `_version: 1`, the keys and every `%{placeholder}`, and translate the
values. `cargo test i18n` checks that every language has every file and that keys and
placeholders match English. Counts such as `%{count}` have no plural forms, so word them to read
right for any number.

## Development

```sh
just run     # replaces the running backend, with debug logging
just check   # clippy, warnings as errors
just test
```

Building needs the libraries GPUI links (wayland, libxkbcommon with its X11 part, libxcb,
fontconfig and a Vulkan loader with a driver) and libpipewire with libclang (for its bindings).

## License

MIT OR Apache-2.0
