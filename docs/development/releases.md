# Releases

Back to the [project README](../../README.md).

Releases are built by `.github/workflows/release.yml`.

- **Trigger:** push a bare semver tag (`0.6.0`, no `v`), or run the workflow by hand: a manual run builds everything as a dry run and keeps the files as workflow artifacts.
- **Version:** the tag must equal the `version` in `Cargo.toml`, or the `test` job fails with `tag != Cargo.toml`. Bump `Cargo.toml` (and `Cargo.lock`) first, commit, then tag.
- **Test job:** on Ubuntu 24.04, `cargo fmt --all -- --check`, `cargo clippy --all-targets --locked -- -D warnings` and `cargo test --locked`.
- **Build job:** natively on x86_64 (`ubuntu-24.04`) and aarch64 (`ubuntu-24.04-arm`), no cross-compilation: `cargo build --release --locked`. Each target is packaged as `xdg-desktop-portal-gpui-<version>-<target>.tar.gz` with a `.sha256`, unpacking to a directory with the binary next to the `justfile`, `data/`, `README.md` and both licences, so `sudo just install` works from inside it.
- **Release job:** for tags only, creates the GitHub Release `xdg-desktop-portal-gpui <tag>` with the archives, their checksums and notes generated from the commit subjects since the previous tag.
