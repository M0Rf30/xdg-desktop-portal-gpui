# xdg-desktop-portal-gpui

An [xdg-desktop-portal](https://flatpak.github.io/xdg-desktop-portal/) backend whose dialogs are
drawn with [GPUI](https://github.com/zed-industries/gpui): no GTK, no Qt. Written for niri with the
Mandara shell, and usable on any Wayland compositor for the parts that don't need one.

![The app chooser](docs/app-chooser.png)

## Interfaces

| Interface | How |
|---|---|
| AppChooser | Dialog with search and "Always use for this type" (`~/.config/mimeapps.list`). It also makes the frontend export **OpenURI**, so sandboxed apps can open files and folders |
| Access | Permission dialog with the requested choices (checkboxes, radio groups) |
| Account | Name, username and picture (AccountsService, `~/.face`), editable before sharing |
| Background | Running/focused apps from niri's IPC event stream; a dialog when an app keeps running in the background; autostart files |
| DynamicLauncher | Confirmation dialog with icon and editable name |
| Email | Builds a `mailto:` URI and opens the default mail client (Thunderbird gets `-compose` so attachments work) |
| Inhibit | Idle through `org.freedesktop.ScreenSaver` (niri), suspend and logout through logind locks; session monitor with query-end |
| Lockdown | `disable-*` flags from the config file |
| Notification | Forwarded to the `org.freedesktop.Notifications` server (Mandara), with buttons, inline reply, icons and sounds |
| Print | Printer dialog over CUPS (`lp`, `lpstat`, `lpoptions`), plus "Print to file" |
| ScreenCast | Screen/window picker over niri's `org.gnome.Mutter.ScreenCast`, with restore tokens |
| Screenshot | niri's `org.gnome.Shell.Screenshot`, with an interactive dialog (pointer, delay) and PickColor |
| Settings | `org.freedesktop.appearance` from Mandara's theme or the config file, Mandara's colours as `io.github.m0rf30.Palette`, fonts, text scale and cursor as `org.gnome.desktop.interface`, plus any extra namespaces |
| Usb | Device permission dialog with read-only/read-write choice |
| Wallpaper | Preview dialog; sets the desktop and lock screen through `mandara msg` |

FileChooser is not implemented: route it to another backend (cosmic, skwir).

## Install

From a release archive, or after `just build-release`:

```sh
sudo just install
```

It installs `/usr/lib/xdg-desktop-portal-gpui`, the portal descriptor `gpui.portal`, the D-Bus
activation file and the systemd user unit. Arch users can install
`xdg-desktop-portal-gpui-bin` or `xdg-desktop-portal-gpui-git` from the AUR.

Then route the portals to it, for example in `/etc/xdg-desktop-portal/niri-portals.conf` (or
`~/.config/xdg-desktop-portal/niri-portals.conf`):

```ini
[preferred]
default=gpui;
org.freedesktop.impl.portal.FileChooser=skwir;
org.freedesktop.impl.portal.Secret=oo7-portal;
```

and restart the frontend: `systemctl --user restart xdg-desktop-portal`.

The dialogs are ordinary toplevel windows with the app id `xdg-desktop-portal-gpui` (GPUI can't
parent a window to another app's surface). On niri, make them float:

```kdl
window-rule {
    match app-id="^xdg-desktop-portal-gpui$"
    open-floating true
    open-focused true
}
```

## Configuration

`$XDG_CONFIG_HOME/xdg-desktop-portal-gpui/config.toml`, reloaded when it changes. Every key is
optional; see [`data/config.toml`](data/config.toml) for the commented example.

While `follow-mandara` is on, the Settings portal also publishes, live, when Mandara's files change:

- `io.github.m0rf30.Palette`: `bg`, `fg`, `panel`, `surface`, `surface-raised`, `titlebar`,
  `border`, `accent`, `accent-fg`, `success`, `warning`, `error` (and `name`) as `#rrggbb` or
  `#rrggbbaa` strings, from `~/.config/gtk-4.0/mandara-colors.css`.
- `org.gnome.desktop.interface`: `text-scaling-factor`, `font-name`, `monospace-font-name` from
  Mandara's `[typography]`, and `cursor-theme`, `cursor-size` from `[compositor.input.cursor]`
  (falling back to `XCURSOR_THEME` / `XCURSOR_SIZE` of the portal's environment).

Keys under `[settings."<namespace>"]` override these one by one; `follow-mandara = false` drops
them.

## Development

```sh
just run     # replaces the running backend, with debug logging
just check   # clippy, warnings as errors
just test
```

Building needs the libraries GPUI links: wayland, libxkbcommon (with its X11 part), libxcb, fontconfig and a Vulkan
loader with a driver.

## License

MIT OR Apache-2.0
