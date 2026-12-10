//! Embeds every SVG in `assets/icons` so `widgets::icon("name")` finds it without a list to
//! keep in sync.

use std::{env, fs, path::Path};

fn main() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut names: Vec<String> = fs::read_dir(&dir)
        .expect("assets/icons exists")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension()? == "svg").then(|| path.file_stem()?.to_str().map(str::to_owned))?
        })
        .collect();
    names.sort();
    let entries: String = names
        .iter()
        .map(|name| {
            format!(
                "(\"icons/{name}.svg\", include_bytes!(\"{}\").as_slice()),\n",
                dir.join(format!("{name}.svg")).display()
            )
        })
        .collect();
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("icons.rs");
    fs::write(out, format!("&[\n{entries}]")).unwrap();

    // rust_i18n::i18n! reads locales/ at compile time without telling cargo.
    watch(&Path::new(env!("CARGO_MANIFEST_DIR")).join("locales"));
}

fn watch(dir: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            watch(&path);
        } else {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}
