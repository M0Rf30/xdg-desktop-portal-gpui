# Install

Back to the [project README](../../README.md).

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

This backend implements Secret itself ([interfaces](../usage/interfaces.md)); the `Secret` line is only needed to send that interface to another backend (`oo7-portal` here) instead. Add `org.freedesktop.impl.portal.FileChooser=skwir;` to keep another file chooser. Then restart
the frontend: `systemctl --user restart xdg-desktop-portal`. sway and Hyprland ship their own
`*-portals.conf` that point at -wlr / -hyprland: the file in your home overrides it.

Next: [compositor setup](../usage/compositors.md#setup-per-compositor) (GlobalShortcuts on niri, window rules), [configuration](../configuration/overview.md).
