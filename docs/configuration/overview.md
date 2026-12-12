# Configuration

Back to the [project README](../../README.md).

`$XDG_CONFIG_HOME/xdg-desktop-portal-gpui/config.toml`, reloaded when it changes. Every key is
optional; see [`data/config.toml`](../../data/config.toml) for the commented example.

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

## Look

The dialogs take their look from [Zed](https://zed.dev)'s One Dark and One Light themes (flat surfaces told apart by a step of lightness, 1 px borders, small radii, a compact 14 px type scale; Zed's design values, none of its code) and follow the desktop: the Settings portal's `color-scheme`, `accent-color` and `contrast`, the interface font and the text scale. The desktop's accent replaces One's blue and the roles that depend on it are derived from it. With Mandara they use its palette (`io.github.m0rf30.Palette`, listed above). `reduced-motion` is honoured too.

## Icon theme

The dialogs draw app icons from the icon theme named by `icon-theme` in `[settings."org.gnome.desktop.interface"]`,
else Mandara's `[appearance] icon_theme` (which is not published to applications), else the
desktop's: `gtk-icon-theme-name` of GTK 4, then GTK 3, then `[Icons] Theme` of KDE's `kdeglobals`
(Plasma: KDE first); Adwaita when none is set. An icon is looked up in that theme (every icon
directory that has it: `~/.icons`, `$XDG_DATA_HOME/icons`, `$XDG_DATA_DIRS/icons`), the themes it
inherits, `hicolor`, then loose in those directories and `pixmaps`; a theme that is not installed
is skipped. PNG and SVG are used, at any size the theme or Flatpak ships (`512x512`, `1024x1024`,
`scalable`), preferring one made for the wanted size, else a bigger one.

## Wallpaper

See [wallpaper](wallpaper.md).

## Languages

The language comes from the environment, not the config file; see [languages](../usage/languages.md).
