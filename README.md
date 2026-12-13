# xdg-desktop-portal-gpui

An [xdg-desktop-portal](https://flatpak.github.io/xdg-desktop-portal/) backend whose dialogs are
drawn with [GPUI](https://github.com/zed-industries/gpui): no GTK, no Qt. It started on niri with
the Mandara shell and runs on any Wayland compositor: what a compositor's own IPC does best is
used where it exists (niri, sway, Hyprland), and standard Wayland protocols cover the rest.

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

## Features

- Runs on niri, sway, Hyprland and other wlroots-style compositors: the compositor's IPC where it exists, standard Wayland protocols elsewhere ([compositors](docs/usage/compositors.md))
- Every portal interface a desktop needs: AppChooser, Access, Account, Background, Clipboard, DynamicLauncher, Email, FileChooser, GlobalShortcuts, Inhibit, InputCapture, Lockdown, Notification, Print, RemoteDesktop, ScreenCast, Screenshot, Secret, Settings, Usb and Wallpaper ([interfaces](docs/usage/interfaces.md))
- A file chooser with recent files, devices, thumbnails and a grid view; a print dialog with the printer's own options and page setup
- The look of [Zed](https://zed.dev)'s One Dark and One Light, following the desktop's colour scheme, accent, contrast, font and text scale, or Mandara's palette ([configuration](docs/configuration/overview.md))
- English and 44 translations, with right-to-left layout for Arabic, Hebrew and Persian ([languages](docs/usage/languages.md))
- InputCapture over EIS with pointer barriers; Secret kept in your Secret Service ([interfaces](docs/usage/interfaces.md))
- One config file, reloaded when it changes ([configuration](docs/configuration/overview.md))

## Quickstart

```sh
sudo just install    # from a release archive, or after `just build-release`
```

Route the portals to it in `~/.config/xdg-desktop-portal/<desktop>-portals.conf` (or `portals.conf`):

```ini
[preferred]
default=gpui;
org.freedesktop.impl.portal.Secret=oo7-portal;
```

then `systemctl --user restart xdg-desktop-portal`. Arch users can take `xdg-desktop-portal-gpui-bin` or
`xdg-desktop-portal-gpui-git` from the AUR. It needs libpipewire at run time.

More: [Install](docs/getting-started/install.md) · [compositor setup and window rules](docs/usage/compositors.md#setup-per-compositor) ·
[configuration](docs/configuration/overview.md) · [`config.toml` example](data/config.toml).

## Documentation

Index of all pages: [`docs/README.md`](docs/README.md).

| Section | Contents |
|---|---|
| [Getting started](docs/getting-started/install.md) | Install, routing the portals to the backend |
| [Usage](docs/usage/compositors.md) | [Compositors](docs/usage/compositors.md) (per-compositor matrix, setup, window rules), [interfaces](docs/usage/interfaces.md), [languages](docs/usage/languages.md) |
| [Configuration](docs/configuration/overview.md) | Config file, appearance sources, Mandara palette, icon theme, [wallpaper](docs/configuration/wallpaper.md) |
| [Development](docs/development/contributing.md) | Build, `just` recipes, tests, gpui pin and vendored crate, [releases](docs/development/releases.md) |

## Contributing, security, license

- Contributing: fork, branch, make your change with tests, run `just check` and `just test`, open a pull request ([development guide](docs/development/contributing.md))
- Issues: <https://github.com/M0Rf30/xdg-desktop-portal-gpui/issues>
- License: [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option
