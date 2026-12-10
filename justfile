name := 'xdg-desktop-portal-gpui'

# Path to root file system, which defaults to `/`.
rootdir := ''
# The prefix for the `/usr` directory.
prefix := '/usr'
# The location of the cargo target directory.
cargo-target-dir := env('CARGO_TARGET_DIR', 'target')
# Binary to install: the one next to the justfile (release tarballs), else the cargo build.
bin-src := if path_exists(justfile_directory() / name) == 'true' { justfile_directory() / name } else { cargo-target-dir / 'release' / name }

base-dir := absolute_path(clean(rootdir / prefix))
bin-dst := base-dir / 'lib' / name
portal-dst := base-dir / 'share' / 'xdg-desktop-portal' / 'portals' / 'gpui.portal'
dbus-dst := base-dir / 'share' / 'dbus-1' / 'services' / 'org.freedesktop.impl.portal.desktop.gpui.service'
unit-dst := base-dir / 'lib' / 'systemd' / 'user' / name + '.service'
config-dst := base-dir / 'share' / 'doc' / name / 'config.toml'
# Where D-Bus and systemd start the binary from: the installed path without `rootdir`.
bin-exec := absolute_path(clean('/' / prefix)) / 'lib' / name

default: build-release

build-debug *args:
    cargo build {{args}}

build-release *args: (build-debug '--release' args)

check *args:
    cargo clippy --all-targets {{args}} -- -D warnings

test *args:
    cargo test {{args}}

# Runs it in place of the installed backend, for debugging.
run *args:
    env RUST_LOG=xdg_desktop_portal_gpui=debug cargo run --release -- --replace {{args}}

# Installs the binary, the portal descriptor, the D-Bus activation file and the systemd unit
install:
    install -Dm0755 {{bin-src}} {{bin-dst}}
    install -Dm0644 data/gpui.portal {{portal-dst}}
    install -Dm0644 data/org.freedesktop.impl.portal.desktop.gpui.service {{dbus-dst}}
    install -Dm0644 data/{{name}}.service {{unit-dst}}
    install -Dm0644 data/config.toml {{config-dst}}
    sed -i 's|^Exec=.*|Exec={{bin-exec}}|' {{dbus-dst}}
    sed -i 's|^ExecStart=.*|ExecStart={{bin-exec}}|' {{unit-dst}}

uninstall:
    rm -f {{bin-dst}} {{portal-dst}} {{dbus-dst}} {{unit-dst}} {{config-dst}}
