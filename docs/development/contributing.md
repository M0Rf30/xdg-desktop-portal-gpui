# Contributing

Back to the [project README](../../README.md).

Fork, branch, make your change with tests, run `just check` and `just test`, open a pull request.

## Build

```sh
just run     # replaces the running backend, with debug logging
just check   # clippy, warnings as errors
just test
```

Other recipes: `just build-debug`, `just build-release` (the default), `sudo just install` and `just uninstall` (see [install](../getting-started/install.md)).

Building needs the libraries GPUI links (wayland, libxkbcommon with its X11 part, libxcb, fontconfig and a Vulkan loader with a driver) and libpipewire with libclang (for its bindings). On Ubuntu 24.04 the release workflow installs `pkg-config libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-dev libxcb-shape0-dev libxcb-xfixes0-dev libxcb-randr0-dev libxcb-xinput-dev libegl1-mesa-dev libgles2-mesa-dev libglib2.0-dev libfontconfig-dev libpipewire-0.3-dev libspa-0.2-dev libclang-dev`.

## Tests

`just test` runs the unit tests, which need no session. Tests that need something live are `#[ignore]`d with the reason in the attribute; run them on the matching session with `cargo test -- --ignored <name>`:

| Test | Needs |
|---|---|
| `idle_inhibit` | a Wayland session with `zwlr_layer_shell_v1` and `zwp_idle_inhibit_manager_v1` (niri, sway, Hyprland) |
| `host_compositor_has_what_capture_needs` | any Wayland compositor with `zwlr_layer_shell_v1`, `zwp_pointer_constraints_v1` and `zwp_relative_pointer_manager_v1`; it is only asked for its globals |
| `live_capture` (round trip), `live_keyboard_only` | a headless sway of its own, with a private `XDG_RUNTIME_DIR` and its `WAYLAND_DISPLAY` set: `WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman sway -c <config>`. It has no keyboard to take a keymap from, so hold a virtual keyboard open while the test runs, e.g. `wtype -s 900000` |
| the sway layout test (`compositor/sway.rs`) | a running sway (`SWAYSOCK`, `WAYLAND_DISPLAY`), e.g. a headless one with two outputs of different scales: the layout the Wayland protocols report must be sway's own |
| the Hyprland IPC tests (`compositor/hyprland.rs`) | a running Hyprland, a nested one is fine, with its sockets in `$XDG_RUNTIME_DIR/hypr` and no `NIRI_SOCKET`; one of them reloads the configuration |
| the Background tests | a niri session (event stream of windows); a Wayland session with `zwlr_foreign_toplevel_manager_v1` (niri has it) |
| the PipeWire tests (`pipewire_stream.rs`) | a running PipeWire daemon: a node on a synthetic source is checked against the registry and read through a second client |
| `live_queue` (`cargo test --locked live_queue -- --ignored`) | a running CUPS daemon; `XDPG_LIVE_PRINTER` names a queue whose PPD has a `Resolution` option. For a daemon of your own point `CUPS_SERVER` at its socket and `CUPS_SERVERROOT` at its configuration so `lpoptions` finds the PPD |
| the bidi text-field test (`input.rs`) | a system font with Hebrew letters (Noto Sans Hebrew, DejaVu Sans) |

`cargo test i18n` checks the translations ([languages](../usage/languages.md#translating)).

## gpui and the vendored crate

gpui comes from its `main` branch at a pinned `rev` in `Cargo.toml`, since the fixes the portal relies on (such as the Vulkan-only instance first, <https://github.com/zed-industries/gpui/pull/452>) are in no release yet. `vendor/gpui_platform_linux` is a local copy of that crate from the same commit, wired in through `[patch."https://github.com/zed-industries/gpui"]`; bump `rev` in `Cargo.toml` and in `vendor/gpui_platform_linux/Cargo.toml` together, and refresh the copy from the new commit. It is changed for memory and size: at most four background worker threads instead of one per core, and the notification client (notify-rust), which this portal never calls, left out through the `system-notifications` feature. A third difference serves key capture for GlobalShortcuts: `last_key_press` gives the unmodified keysym of the key just pressed, which gpui's `Keystroke` loses (it drops Shift for symbols, strips `KP_` and guesses US positions). The Secret Service client (oo7) is off too, through gpui's own `keyring` feature. `Cargo.toml` also carries two zed-industries git patches, for `calloop` (limits idle callbacks to about 10 ms per event-loop dispatch so a flood of them cannot starve input and display events; not in any calloop release) and `khronos-egl` (returns an error instead of panicking when an EGL call fails but `eglGetError` reports `EGL_SUCCESS`, which some drivers do; not upstream). Drop a patch when gpui has an equivalent.

Upstreaming status:

- Worker thread count (`GPUI_BACKGROUND_THREADS`) and optional notify-rust (feature `system-notifications`) in `gpui_platform_linux`: branches `background-thread-count` and `optional-keyring-notifications` on <https://github.com/M0Rf30/gpui>, to be proposed in a GitHub Discussion first, as gpui's `CONTRIBUTING.md` asks for features.
- Ending the key repeat of a window that closes (`drop_window` in `src/linux/wayland/client.rs`; without it the Enter that confirmed one dialog could confirm the next) is proposed in [zed-industries/gpui#1235](https://github.com/zed-industries/gpui/pull/1235).
- `last_key_press` is not proposed upstream yet.
- Releasing the GPU context with no window (<https://github.com/zed-industries/gpui/issues/375>) needs no patch: `src/memory.rs` puts gpui in headless mode with the public `App::request_windowing`, which drops the display connection and the context once the last dialog is gone, and trims the heap.

The release profile builds for size (`opt-level = "z"`, fat LTO, one codegen unit, `panic = "abort"`, stripped): the dialogs draw on the GPU, so it costs nothing visible, and a dialog maps as fast as with `"s"` because the smaller binary pages in faster. 31 MB with thin LTO and `-O3`, 21.4 MB with `"s"`, 19.6 MB like this.
