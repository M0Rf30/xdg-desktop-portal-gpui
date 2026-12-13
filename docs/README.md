# xdg-desktop-portal-gpui documentation

Back to the [project README](../README.md).

## Getting started

- [Install](getting-started/install.md): release archive, `just install`, routing the portals to the backend.

## Usage

- [Compositors](usage/compositors.md): what each portal uses on niri, sway, Hyprland and other wlroots-style compositors; per-compositor setup and window rules.
- [Interfaces](usage/interfaces.md): every portal interface and how it works.
- [Languages](usage/languages.md): the 44 translations, how the language is chosen, right-to-left layout, translating.

## Configuration

- [Overview](configuration/overview.md): `config.toml`, appearance sources, the Mandara palette, the look, the icon theme.
- [Wallpaper](configuration/wallpaper.md): how the Wallpaper portal applies a picture.

## Development

- [Contributing](development/contributing.md): build dependencies, `just` recipes, tests including the live ones, the gpui pin, the vendored gpui crate and its upstream status.
- [Releases](development/releases.md): the tag-triggered release workflow.
