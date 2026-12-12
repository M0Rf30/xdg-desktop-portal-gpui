//! Icon themes: the file behind an icon name, searched as the Icon Theme Specification says: the
//! configured theme, the themes it inherits, `hicolor`, then loose files in the icon
//! directories. Only PNG and SVG come back: the dialogs cannot draw XPM.
//!
//! Where the specification and the files on disk part ways, the files win:
//!
//! - A theme spans every icon directory that has it: Flatpak exports app icons into a `hicolor`
//!   of its own, next to the one of the distribution, and a theme that is not installed at all
//!   (a `gtk-icon-theme-name` nobody installed) is skipped, not an error.
//! - Directories a theme's `index.theme` does not list are searched too (Flatpak apps ship
//!   `512x512` and `1024x1024` icons, whatever the index of the `hicolor` it finds says), and a
//!   theme without an `index.theme` is read from its directory names.
//! - When no directory is made for the wanted size, a bigger icon is preferred to a smaller
//!   one: scaling down stays sharp, scaling up does not.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
};

/// What GTK draws when nothing says otherwise.
const DEFAULT_THEME: &str = "Adwaita";

/// The directories icons are looked up in.
#[derive(Clone, Debug)]
pub struct Roots {
    /// Where themes live: `~/.icons`, then `icons` in `$XDG_DATA_HOME` and in `$XDG_DATA_DIRS`.
    themes: Vec<PathBuf>,
    /// Where an icon that belongs to no theme lives: the theme directories, then `pixmaps`.
    loose: Vec<PathBuf>,
}

impl Roots {
    /// The directories of this process's environment.
    pub fn from_env() -> Self {
        let absolute = |name| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let home = absolute("HOME");
        let data_home =
            absolute("XDG_DATA_HOME").or_else(|| home.as_ref().map(|h| h.join(".local/share")));
        let data_dirs = std::env::var("XDG_DATA_DIRS")
            .ok()
            .filter(|dirs| !dirs.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        Self::new(home.as_deref(), data_home.as_deref(), &data_dirs)
    }

    /// The directories for a home directory, `$XDG_DATA_HOME` and `$XDG_DATA_DIRS`; relative
    /// entries are ignored, as the XDG specification says.
    fn new(home: Option<&Path>, data_home: Option<&Path>, data_dirs: &str) -> Self {
        let data: Vec<PathBuf> = data_home
            .into_iter()
            .map(Path::to_path_buf)
            .chain(data_dirs.split(':').map(PathBuf::from))
            .filter(|dir| dir.is_absolute())
            .collect();
        let mut themes: Vec<PathBuf> = home
            .map(|home| home.join(".icons"))
            .into_iter()
            .chain(data.iter().map(|dir| dir.join("icons")))
            .collect();
        let mut loose = themes.clone();
        loose.extend(data.iter().map(|dir| dir.join("pixmaps")));
        loose.push("/usr/share/pixmaps".into());
        keep_first(&mut themes);
        keep_first(&mut loose);
        Self { themes, loose }
    }
}

/// `paths` without repeats, in order.
fn keep_first(paths: &mut Vec<PathBuf>) {
    let mut seen = HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
}

/// The icon `name` at `size` pixels: in `theme` (`None`: GTK's default), the themes it inherits
/// and `hicolor`, else as a loose file. A name that ends in an image extension (`Icon=foo.png`)
/// is the name without it.
pub fn find(roots: &Roots, name: &str, size: u16, theme: Option<&str>) -> Option<PathBuf> {
    let name = [".png", ".svg"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
        .unwrap_or(name);
    if !is_name(name) {
        return None;
    }
    let size = u32::from(size);
    let mut themes = Vec::new();
    let mut seen = HashSet::new();
    collect(
        roots,
        theme.unwrap_or(DEFAULT_THEME),
        &mut themes,
        &mut seen,
    );
    collect(roots, "hicolor", &mut themes, &mut seen);
    themes
        .iter()
        .find_map(|theme| theme.find(name, size))
        .or_else(|| roots.loose.iter().find_map(|dir| file_in(dir, name)))
}

/// A file name or theme name: not a path into some other directory.
fn is_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// Appends `name` to `themes` when it is installed, then the themes it inherits, each once.
fn collect(roots: &Roots, name: &str, themes: &mut Vec<Theme>, seen: &mut HashSet<String>) {
    if !is_name(name) || !seen.insert(name.to_owned()) {
        return;
    }
    let theme = Theme::load(roots, name);
    let parents = theme.index.inherits.clone();
    if !theme.dirs.is_empty() {
        themes.push(theme);
    }
    for parent in parents {
        collect(roots, &parent, themes, seen);
    }
}

/// The PNG, else the SVG, called `name` in `dir`.
fn file_in(dir: &Path, name: &str) -> Option<PathBuf> {
    ["png", "svg"]
        .iter()
        .map(|extension| dir.join(format!("{name}.{extension}")))
        .find(|path| path.is_file())
}

/// A theme as it lies on disk.
struct Theme {
    /// The theme's directory in every icon directory that has it, with the names in it.
    dirs: Vec<ThemeDir>,
    /// What the first `index.theme` says.
    index: Index,
}

struct ThemeDir {
    path: PathBuf,
    /// The entries of `path`: a size directory that is not among them has no icons here.
    entries: HashSet<String>,
}

impl Theme {
    fn load(roots: &Roots, name: &str) -> Self {
        let dirs: Vec<ThemeDir> = roots
            .themes
            .iter()
            .map(|root| root.join(name))
            .filter_map(|path| {
                let entries = fs::read_dir(&path)
                    .ok()?
                    .flatten()
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .collect();
                Some(ThemeDir { path, entries })
            })
            .collect();
        let index = dirs
            .iter()
            .find_map(|dir| fs::read_to_string(dir.path.join("index.theme")).ok())
            .map(|text| Index::parse(&text))
            .unwrap_or_default();
        Self { dirs, index }
    }

    /// The best icon `name` for `size` in this theme: the first one in a directory made for the
    /// size, else the closest.
    fn find(&self, name: &str, size: u32) -> Option<PathBuf> {
        let mut best = None;
        for sub in &self.index.subdirs {
            self.consider(sub, name, size, &mut best);
            if best.as_ref().is_some_and(|(rank, _)| rank.is_exact()) {
                return best.map(|(_, path)| path);
            }
        }
        for sub in &self.unlisted() {
            self.consider(sub, name, size, &mut best);
        }
        best.map(|(_, path)| path)
    }

    /// Replaces `best` with the icon `name` in `sub` when that suits `size` better.
    fn consider(&self, sub: &SubDir, name: &str, size: u32, best: &mut Option<(Rank, PathBuf)>) {
        let rank = sub.rank(size);
        if best.as_ref().is_some_and(|(best, _)| *best <= rank) {
            return;
        }
        let first = sub.path.split('/').next().unwrap_or_default();
        let found = self
            .dirs
            .iter()
            .filter(|dir| dir.entries.contains(first))
            .find_map(|dir| file_in(&dir.path.join(&sub.path), name));
        if let Some(path) = found {
            *best = Some((rank, path));
        }
    }

    /// The directories on disk that the index does not list, read from their names: `64x64/apps`
    /// (or `64x64@2/apps`), `scalable/apps` and `apps/64`.
    fn unlisted(&self) -> Vec<SubDir> {
        let listed: HashSet<&str> = self
            .index
            .subdirs
            .iter()
            .map(|sub| sub.path.as_str())
            .collect();
        let mut found: Vec<SubDir> = Vec::new();
        for dir in &self.dirs {
            for top in &dir.entries {
                let children = |name: &str| subdirectories(&dir.path.join(name));
                let mut add = |path: String, size: Option<(u32, u32)>| {
                    if listed.contains(path.as_str()) || found.iter().any(|s| s.path == path) {
                        return;
                    }
                    found.push(SubDir::on_disk(path, size));
                };
                if let Some(size) = size_directory(top) {
                    for context in children(top) {
                        add(format!("{top}/{context}"), size);
                    }
                } else {
                    // `apps/64`: the context first.
                    for sized in children(top) {
                        if let Some(size) = size_directory(&sized) {
                            add(format!("{top}/{sized}"), size);
                        }
                    }
                }
            }
        }
        found
    }
}

/// The subdirectories of `dir`, by name.
fn subdirectories(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// What a directory name says of its size: `Some(None)` for `scalable`, `Some(Some((64, 2)))`
/// for `64x64@2` (or `64@2`), `None` for a name that is no size.
fn size_directory(name: &str) -> Option<Option<(u32, u32)>> {
    if name == "scalable" {
        return Some(None);
    }
    let (size, scale) = name.split_once('@').unwrap_or((name, "1"));
    let side = size.split_once('x').map_or(size, |(width, _)| width);
    let (size, scale): (u32, u32) = (side.parse().ok()?, scale.parse().ok()?);
    (size > 0 && scale > 0).then_some(Some((size, scale)))
}

/// What `index.theme` says of a theme.
#[derive(Default)]
struct Index {
    inherits: Vec<String>,
    subdirs: Vec<SubDir>,
}

impl Index {
    fn parse(text: &str) -> Self {
        let mut groups: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
        let mut group = "";
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                group = name;
            } else if let Some((key, value)) = line.split_once('=') {
                groups
                    .entry(group)
                    .or_default()
                    .insert(key.trim(), value.trim());
            }
        }
        let theme = groups.get("Icon Theme");
        let list = |key: &str| -> Vec<&str> {
            theme
                .and_then(|theme| theme.get(key))
                .map(|value| value.split(',').map(str::trim).collect())
                .unwrap_or_default()
        };
        Self {
            inherits: list("Inherits")
                .into_iter()
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
            subdirs: list("Directories")
                .into_iter()
                .chain(list("ScaledDirectories"))
                .filter_map(|path| SubDir::listed(path, groups.get(path)?))
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// Exactly `size`.
    Fixed,
    /// Any size from `min` to `max`.
    Scalable,
    /// `size`, give or take `threshold`.
    Threshold,
}

/// A directory of a theme that holds icons of one size.
struct SubDir {
    /// Relative to the theme's directory, `/`-separated.
    path: String,
    kind: Kind,
    size: u32,
    scale: u32,
    min: u32,
    max: u32,
    threshold: u32,
}

impl SubDir {
    /// The directory `path` with the keys of its group in `index.theme`; `None` when it has no
    /// size or leaves the theme.
    fn listed(path: &str, keys: &HashMap<&str, &str>) -> Option<Self> {
        let number = |key: &str| keys.get(key)?.parse::<u32>().ok();
        let size = number("Size").filter(|size| *size > 0)?;
        if !Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return None;
        }
        Some(Self {
            path: path.to_owned(),
            kind: match keys.get("Type") {
                Some(&"Fixed") => Kind::Fixed,
                Some(&"Scalable") => Kind::Scalable,
                _ => Kind::Threshold,
            },
            size,
            scale: number("Scale").filter(|scale| *scale > 0).unwrap_or(1),
            min: number("MinSize").unwrap_or(size),
            max: number("MaxSize").unwrap_or(size),
            threshold: number("Threshold").unwrap_or(2),
        })
    }

    /// A directory the index does not list, of the size its name says (`None`: `scalable`).
    fn on_disk(path: String, size: Option<(u32, u32)>) -> Self {
        let (kind, size, scale) = match size {
            Some((size, scale)) => (Kind::Fixed, size, scale),
            None => (Kind::Scalable, 1, 1),
        };
        Self {
            path,
            kind,
            size,
            scale,
            min: size,
            max: if kind == Kind::Scalable {
                u32::MAX
            } else {
                size
            },
            threshold: 0,
        }
    }

    /// How well the directory suits icons of `wanted` pixels at scale 1.
    fn rank(&self, wanted: u32) -> Rank {
        let (low, high) = match self.kind {
            Kind::Fixed => (self.size, self.size),
            Kind::Scalable => (self.min, self.max),
            Kind::Threshold => (
                self.size.saturating_sub(self.threshold),
                self.size.saturating_add(self.threshold),
            ),
        };
        let (low, high) = (
            low.saturating_mul(self.scale),
            high.saturating_mul(self.scale),
        );
        Rank {
            inexact: !(self.scale == 1 && (low..=high).contains(&wanted)),
            undersized: wanted > high,
            distance: if wanted < low {
                low - wanted
            } else {
                wanted.saturating_sub(high)
            },
        }
    }
}

/// How well a directory suits a size; the smaller, the better.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    /// The directory is not made for the size.
    inexact: bool,
    /// Its icons are smaller than wanted: they would be scaled up.
    undersized: bool,
    /// How far its sizes are from the wanted one.
    distance: u32,
}

impl Rank {
    fn is_exact(self) -> bool {
        !self.inexact
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory tree under the system's temporary directory, removed when dropped.
    struct Tree(PathBuf);

    impl Tree {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xdpg-icons-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("tree");
            Self(path)
        }

        /// Creates the file `path` (relative to the tree) and returns its full path.
        fn file(&self, path: &str, text: &str) -> PathBuf {
            let full = self.0.join(path);
            fs::create_dir_all(full.parent().expect("parent")).expect("dirs");
            fs::write(&full, text).expect("file");
            full
        }

        fn dir(&self, path: &str) -> PathBuf {
            self.0.join(path)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// `home` is `.`, `data` the data directory `share`, `flatpak` the exports Flatpak adds.
    fn roots(tree: &Tree) -> Roots {
        Roots::new(
            Some(&tree.dir("home")),
            Some(&tree.dir("home/.local/share")),
            &format!(
                "{}:{}:{}",
                tree.dir("flatpak/share").display(),
                tree.dir("usr/local/share").display(),
                tree.dir("usr/share").display()
            ),
        )
    }

    const HICOLOR: &str = "[Icon Theme]\nName=Hicolor\n\
        Directories=48x48/apps,64x64/apps,512x512/apps,scalable/apps\n\
        [48x48/apps]\nSize=48\nType=Threshold\n\
        [64x64/apps]\nSize=64\nType=Threshold\n\
        [512x512/apps]\nSize=512\nType=Threshold\n\
        [scalable/apps]\nSize=128\nMinSize=1\nMaxSize=512\nType=Scalable\n";

    #[test]
    fn a_flatpak_icon_is_found_in_a_hicolor_without_an_index() {
        let tree = Tree::new("flatpak");
        // The distribution's hicolor has the index, the one Flatpak exports has only icons.
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        let zed = tree.file(
            "flatpak/share/icons/hicolor/512x512/apps/dev.zed.Zed.png",
            "",
        );
        let sonda = tree.file(
            "flatpak/share/icons/hicolor/scalable/apps/io.sonda.Sonda.svg",
            "",
        );
        let roots = roots(&tree);
        assert_eq!(find(&roots, "dev.zed.Zed", 64, None), Some(zed));
        assert_eq!(find(&roots, "io.sonda.Sonda", 64, None), Some(sonda));
    }

    #[test]
    fn a_theme_that_is_not_installed_falls_back_to_hicolor() {
        let tree = Tree::new("missing");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        let icon = tree.file("usr/share/icons/hicolor/64x64/apps/kitty.png", "");
        assert_eq!(
            find(&roots(&tree), "kitty", 64, Some("Papirus-Dark")),
            Some(icon)
        );
    }

    #[test]
    fn the_configured_theme_wins_over_hicolor() {
        let tree = Tree::new("theme");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        tree.file("usr/share/icons/hicolor/64x64/apps/kitty.png", "");
        tree.file(
            "home/.local/share/icons/Papirus/index.theme",
            "[Icon Theme]\nDirectories=64x64/apps\n[64x64/apps]\nSize=64\n",
        );
        let themed = tree.file("home/.local/share/icons/Papirus/64x64/apps/kitty.svg", "");
        assert_eq!(
            find(&roots(&tree), "kitty", 64, Some("Papirus")),
            Some(themed)
        );
    }

    #[test]
    fn inherited_themes_are_searched_down_the_chain() {
        let tree = Tree::new("inherits");
        let theme = |name: &str, parent: &str| {
            tree.file(
                &format!("usr/share/icons/{name}/index.theme"),
                &format!(
                    "[Icon Theme]\nInherits={parent}\nDirectories=64x64/apps\n\
                     [64x64/apps]\nSize=64\n"
                ),
            );
        };
        theme("Child", "Parent");
        theme("Parent", "Grandparent,hicolor");
        theme("Grandparent", "");
        let icon = tree.file("usr/share/icons/Grandparent/64x64/apps/foot.png", "");
        assert_eq!(find(&roots(&tree), "foot", 64, Some("Child")), Some(icon));
    }

    #[test]
    fn inheritance_loops_end() {
        let tree = Tree::new("loop");
        for (name, parent) in [("A", "B"), ("B", "A")] {
            tree.file(
                &format!("usr/share/icons/{name}/index.theme"),
                &format!("[Icon Theme]\nInherits={parent}\n"),
            );
        }
        assert_eq!(find(&roots(&tree), "foot", 64, Some("A")), None);
    }

    #[test]
    fn the_directory_made_for_the_size_wins() {
        let tree = Tree::new("exact");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        tree.file("usr/share/icons/hicolor/512x512/apps/app.png", "");
        tree.file("usr/share/icons/hicolor/scalable/apps/app.svg", "");
        let exact = tree.file("usr/share/icons/hicolor/64x64/apps/app.png", "");
        assert_eq!(find(&roots(&tree), "app", 64, None), Some(exact));
    }

    #[test]
    fn a_scalable_svg_serves_any_size_in_its_range() {
        let tree = Tree::new("scalable");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        tree.file("usr/share/icons/hicolor/48x48/apps/app.png", "");
        let svg = tree.file("usr/share/icons/hicolor/scalable/apps/app.svg", "");
        assert_eq!(find(&roots(&tree), "app", 64, None), Some(svg.clone()));
        assert_eq!(find(&roots(&tree), "app", 300, None), Some(svg));
    }

    #[test]
    fn a_bigger_icon_beats_a_smaller_one_when_none_fits() {
        let tree = Tree::new("bigger");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        tree.file("usr/share/icons/hicolor/48x48/apps/app.png", "");
        let big = tree.file("usr/share/icons/hicolor/512x512/apps/app.png", "");
        assert_eq!(find(&roots(&tree), "app", 64, None), Some(big));
        // Nothing bigger: the largest there is.
        tree.file("usr/share/icons/hicolor/48x48/apps/small.png", "");
        let small = tree.dir("usr/share/icons/hicolor/48x48/apps/small.png");
        assert_eq!(find(&roots(&tree), "small", 64, None), Some(small));
    }

    #[test]
    fn sizes_the_index_does_not_list_are_found() {
        let tree = Tree::new("unlisted");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        let huge = tree.file("flatpak/share/icons/hicolor/1024x1024/apps/huge.png", "");
        let odd = tree.file("flatpak/share/icons/hicolor/20x20/apps/odd.png", "");
        let retina = tree.file("flatpak/share/icons/hicolor/256x256@2/apps/retina.png", "");
        let roots = roots(&tree);
        assert_eq!(find(&roots, "huge", 64, None), Some(huge));
        assert_eq!(find(&roots, "odd", 64, None), Some(odd));
        assert_eq!(find(&roots, "retina", 64, None), Some(retina));
    }

    #[test]
    fn a_theme_without_an_index_is_read_from_its_directory_names() {
        let tree = Tree::new("noindex");
        let sized = tree.file("home/.local/share/icons/hicolor/256x256/apps/wine.png", "");
        let by_context = tree.file("home/.icons/Old/apps/48/old.png", "");
        let roots = roots(&tree);
        assert_eq!(find(&roots, "wine", 64, None), Some(sized));
        assert_eq!(find(&roots, "old", 48, Some("Old")), Some(by_context));
    }

    #[test]
    fn loose_icons_are_found_last_and_xpm_is_not_an_icon() {
        let tree = Tree::new("loose");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        let pinentry = tree.file("usr/share/pixmaps/pinentry.png", "");
        tree.file("usr/share/pixmaps/old.xpm", "");
        let flat = tree.file("flatpak/share/icons/flat.svg", "");
        let roots = roots(&tree);
        assert_eq!(find(&roots, "pinentry", 64, None), Some(pinentry));
        assert_eq!(find(&roots, "flat", 64, None), Some(flat));
        assert_eq!(find(&roots, "old", 64, None), None);
    }

    #[test]
    fn the_first_data_directory_wins() {
        let tree = Tree::new("order");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        let user = tree.file("home/.local/share/icons/hicolor/64x64/apps/app.png", "");
        tree.file("flatpak/share/icons/hicolor/64x64/apps/app.png", "");
        tree.file("usr/share/icons/hicolor/64x64/apps/app.png", "");
        assert_eq!(find(&roots(&tree), "app", 64, None), Some(user));
    }

    #[test]
    fn relative_data_directories_are_ignored() {
        let roots = Roots::new(None, None, "relative/share:/abs/share:/abs/share");
        assert_eq!(roots.themes, [PathBuf::from("/abs/share/icons")]);
        assert_eq!(
            roots.loose,
            [
                PathBuf::from("/abs/share/icons"),
                PathBuf::from("/abs/share/pixmaps"),
                PathBuf::from("/usr/share/pixmaps"),
            ]
        );
    }

    #[test]
    fn names_with_an_image_extension_or_dots_are_looked_up_whole() {
        let tree = Tree::new("names");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        let named = tree.file("usr/share/icons/hicolor/64x64/apps/foo.png", "");
        let wine = tree.file("usr/share/icons/hicolor/64x64/apps/A384_regedit.0.png", "");
        let roots = roots(&tree);
        assert_eq!(find(&roots, "foo.png", 64, None), Some(named.clone()));
        assert_eq!(find(&roots, "foo.svg", 64, None), Some(named));
        assert_eq!(find(&roots, "A384_regedit.0", 64, None), Some(wine));
    }

    #[test]
    fn names_cannot_leave_the_icon_directories() {
        let tree = Tree::new("escape");
        tree.file("usr/share/icons/hicolor/index.theme", HICOLOR);
        tree.file("usr/share/icons/hicolor/64x64/apps/foo.png", "");
        tree.file("secret.png", "");
        let roots = roots(&tree);
        for name in ["../../../../../secret", "apps/foo", "", "..", "/etc/passwd"] {
            assert_eq!(find(&roots, name, 64, None), None, "{name}");
        }
        for theme in ["../hicolor", "a/b", ".."] {
            let found = find(&roots, "foo", 64, Some(theme));
            // The bad theme name is dropped and hicolor serves the icon.
            assert_eq!(
                found,
                Some(tree.dir("usr/share/icons/hicolor/64x64/apps/foo.png")),
                "{theme}"
            );
        }
    }

    #[test]
    fn an_index_cannot_name_a_directory_outside_its_theme() {
        let tree = Tree::new("indexescape");
        tree.file(
            "usr/share/icons/Evil/index.theme",
            "[Icon Theme]\nDirectories=../../../../elsewhere\n[../../../../elsewhere]\nSize=64\n",
        );
        tree.file("elsewhere/foo.png", "");
        assert_eq!(find(&roots(&tree), "foo", 64, Some("Evil")), None);
    }

    #[test]
    fn the_index_gives_sizes_scales_and_defaults() {
        let index = Index::parse(
            "[Icon Theme]\nInherits = Adwaita, hicolor\n\
             Directories=a/apps,b/apps,no-size\nScaledDirectories=c/apps\n\
             [a/apps]\nSize=32\nType=Fixed\n\
             [b/apps]\nSize=64\nMinSize=16\nMaxSize=256\nType=Scalable\n\
             [c/apps]\nSize=32\nScale=2\n\
             [no-size]\nType=Fixed\n",
        );
        assert_eq!(index.inherits, ["Adwaita", "hicolor"]);
        let paths: Vec<_> = index.subdirs.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(paths, ["a/apps", "b/apps", "c/apps"]);
        let [a, b, c] = &index.subdirs[..] else {
            panic!("three directories")
        };
        assert_eq!((a.kind, a.size, a.scale), (Kind::Fixed, 32, 1));
        assert_eq!((b.kind, b.min, b.max), (Kind::Scalable, 16, 256));
        assert_eq!(
            (c.kind, c.scale, c.threshold, c.min, c.max),
            (Kind::Threshold, 2, 2, 32, 32)
        );
        assert!(a.rank(32).is_exact());
        assert!(!a.rank(33).is_exact());
        assert!(b.rank(100).is_exact());
        // 32@2 is 64 pixels: closest to 64, but made for scale 2.
        assert_eq!(
            c.rank(64),
            Rank {
                inexact: true,
                undersized: false,
                distance: 0
            }
        );
    }

    #[test]
    fn directory_names_give_their_size() {
        assert_eq!(size_directory("64x64"), Some(Some((64, 1))));
        assert_eq!(size_directory("512x512@2"), Some(Some((512, 2))));
        assert_eq!(size_directory("48"), Some(Some((48, 1))));
        assert_eq!(size_directory("scalable"), Some(None));
        for not in ["apps", "symbolic", "0x0", "64x64@0", ""] {
            assert_eq!(size_directory(not), None, "{not}");
        }
    }
}
