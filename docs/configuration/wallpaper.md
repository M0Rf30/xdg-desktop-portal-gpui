# Wallpaper

The `[wallpaper]` table of [`config.toml`](overview.md). Back to the [project README](../../README.md).

The Wallpaper portal applies a picture through `[wallpaper] command` when set, then Mandara,
then awww/swww, sway, Hyprland's hyprpaper, Plasma, GNOME or Cinnamon. The lock screen picture
is only set through `lock-command` or Mandara.

Applications set the picture through the portal; it is copied to `$XDG_DATA_HOME/backgrounds` first. The picture is applied by the first of these that works:

1. `command` (the desktop picture) and `lock-command` (the lock screen picture);
2. the Mandara shell, when its `mandara` command exists and the shell runs;
3. what the session offers: awww or swww when their daemon runs, sway (`output * bg`), Hyprland with hyprpaper (`hyprctl hyprpaper`), KDE Plasma (`plasma-apply-wallpaperimage`), GNOME and Cinnamon (`gsettings`).

The lock screen is only set through `lock-command` or Mandara. Without either, a request for the lock screen alone fails, and one for both sets the desktop picture and logs that the lock screen was left alone.

A command is an array: the program, then its arguments, where `{path}` is replaced with the picture's path. It runs directly, not through a shell, and must contain `{path}`:

```toml
[wallpaper]
command = ["swaybg-set", "{path}"]
lock-command = ["my-lock-wallpaper", "--image", "{path}"]
```
