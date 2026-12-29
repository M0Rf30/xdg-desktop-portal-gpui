//! What the frontend asks for, read from the `a{sv}` options of the three methods into
//! plain values, and the answer written back.

use std::{collections::HashMap, ffi::OsString, path::PathBuf};

use zbus::{OwnedVariant, Variant};

use super::{
    filter::{Filter, WireFilter},
    paths,
};
use crate::request::Results;

pub type Dict = HashMap<String, OwnedVariant>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `OpenFile`.
    Open { multiple: bool, directory: bool },
    /// `SaveFile`.
    Save,
    /// `SaveFiles`: a folder to put several named files in.
    SaveFiles,
}

impl Mode {
    /// `OpenFile` with the `multiple` and `directory` options of `options`.
    pub fn open(options: &Dict) -> Self {
        let flag = |key| get::<bool>(options, key).unwrap_or(false);
        Mode::Open {
            multiple: flag("multiple"),
            directory: flag("directory"),
        }
    }

    /// Whether what the user picks is a folder.
    pub fn picks_folders(self) -> bool {
        matches!(
            self,
            Mode::Open {
                directory: true,
                ..
            } | Mode::SaveFiles
        )
    }

    /// Whether the list shows files at all. `SaveFiles` shows them, out of reach, so the
    /// user sees what a folder holds.
    pub fn lists_files(self) -> bool {
        !matches!(
            self,
            Mode::Open {
                directory: true,
                ..
            }
        )
    }

    pub fn multiple(self) -> bool {
        matches!(self, Mode::Open { multiple: true, .. })
    }
}

/// A control the app asked for next to the file list.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub kind: ChoiceKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChoiceKind {
    /// A choice among `(id, label)` options; `selected` indexes them.
    Combo {
        options: Vec<(String, String)>,
        selected: usize,
    },
    /// A choice with no options is a check box.
    Boolean(bool),
}

impl Choice {
    /// `(id, label, options, initial)` as sent.
    fn from_wire(
        (id, label, options, initial): (String, String, Vec<(String, String)>, String),
    ) -> Self {
        let kind = if options.is_empty() {
            ChoiceKind::Boolean(initial == "true")
        } else {
            let selected = options.iter().position(|(o, _)| *o == initial).unwrap_or(0);
            ChoiceKind::Combo { options, selected }
        };
        Self { id, label, kind }
    }

    /// The `(id, value)` pair sent back: the id of the chosen option, or `true`/`false`.
    pub fn answer(&self) -> (String, String) {
        let value = match &self.kind {
            ChoiceKind::Combo { options, selected } => options[*selected].0.clone(),
            ChoiceKind::Boolean(on) => on.to_string(),
        };
        (self.id.clone(), value)
    }
}

/// Everything a request asks the dialog to do.
#[derive(Clone, Debug)]
pub struct Spec {
    pub mode: Mode,
    pub title: String,
    /// Label of the accept button, mnemonic marker removed.
    pub accept_label: Option<String>,
    pub filters: Vec<Filter>,
    /// Which of `filters` is shown first.
    pub current_filter: usize,
    pub choices: Vec<Choice>,
    /// Suggested file name (`SaveFile`).
    pub current_name: Option<String>,
    pub current_folder: Option<PathBuf>,
    /// The file being saved over (`SaveFile`).
    pub current_file: Option<PathBuf>,
    /// Names of the files to save (`SaveFiles`).
    pub files: Vec<OsString>,
}

fn get<T: TryFrom<OwnedVariant>>(options: &Dict, key: &str) -> Option<T> {
    T::try_from(options.get(key)?.try_clone().ok()?).ok()
}

impl Spec {
    pub fn from_options(mode: Mode, title: String, options: &Dict) -> Self {
        let mut filters: Vec<Filter> = get::<Vec<WireFilter>>(options, "filters")
            .unwrap_or_default()
            .into_iter()
            .map(Filter::from_wire)
            .collect();
        let requested = get::<WireFilter>(options, "current_filter").map(Filter::from_wire);
        // The filter that starts selected, kept as an index; one the list lacks joins it.
        let current_filter = match requested {
            Some(wanted) => filters
                .iter()
                .position(|f| *f == wanted)
                .unwrap_or_else(|| {
                    filters.push(wanted);
                    filters.len() - 1
                }),
            None => 0,
        };
        let bytes = |key: &str| get::<Vec<u8>>(options, key).and_then(|b| paths::from_bytes(&b));
        Self {
            mode,
            title,
            accept_label: get::<String>(options, "accept_label")
                .map(|label| super::super::print::accept_label(&label))
                .filter(|label| !label.is_empty()),
            filters,
            current_filter,
            choices: get::<Vec<(String, String, Vec<(String, String)>, String)>>(
                options, "choices",
            )
            .unwrap_or_default()
            .into_iter()
            .map(Choice::from_wire)
            .collect(),
            // The app proposes a name, not a place: `../x` or `/etc/x` must not leave the
            // folder the dialog shows.
            current_name: get::<String>(options, "current_name")
                .and_then(|n| paths::file_name(n.as_bytes(), "").into_string().ok())
                .filter(|n| !n.is_empty()),
            current_folder: bytes("current_folder"),
            current_file: bytes("current_file"),
            files: get::<Vec<Vec<u8>>>(options, "files")
                .unwrap_or_default()
                .iter()
                .map(|name| paths::file_name(name, "file"))
                .collect(),
        }
    }
}

/// What the user chose.
#[derive(Debug)]
pub struct Answer {
    /// The files or folders picked; for `SaveFiles` one per requested file, in order.
    pub paths: Vec<PathBuf>,
    /// The folder the dialog ended in, for the next dialog of the app to start from.
    pub folder: PathBuf,
    pub choices: Vec<(String, String)>,
    /// Index into the request's filters.
    pub filter: Option<usize>,
    /// Open with write access (`OpenFile` only).
    pub writable: Option<bool>,
}

fn variant<'a>(value: impl Into<Variant<'a>>) -> OwnedVariant {
    OwnedVariant::try_from(value.into()).expect("a value without file descriptors")
}

/// The results of a successful call.
pub fn results(spec: &Spec, answer: Answer) -> Results {
    let mut results = Results::new();
    let uris: Vec<String> = answer.paths.iter().map(|p| paths::uri(p)).collect();
    results.insert("uris".into(), variant(uris));
    if !spec.choices.is_empty() {
        results.insert("choices".into(), variant(answer.choices));
    }
    if let Some(filter) = answer.filter.and_then(|i| spec.filters.get(i)) {
        results.insert("current_filter".into(), variant(filter.to_wire()));
    }
    if let Some(writable) = answer.writable {
        results.insert("writable".into(), variant(writable));
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(entries: Vec<(&str, OwnedVariant)>) -> Dict {
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect()
    }

    fn images() -> WireFilter {
        (
            "Images".into(),
            vec![(0, "*.png".into()), (1, "image/jpeg".into())],
        )
    }

    fn text() -> WireFilter {
        ("Text".into(), vec![(1, "text/plain".into())])
    }

    #[test]
    fn filters_and_the_current_one_are_read() {
        let options = dict(vec![
            ("filters", variant(vec![images(), text()])),
            ("current_filter", variant(text())),
        ]);
        let spec = Spec::from_options(Mode::Save, "t".into(), &options);
        assert_eq!(spec.filters.len(), 2);
        assert_eq!(spec.current_filter, 1);
        assert_eq!(spec.filters[0].name, "Images");
    }

    #[test]
    fn a_current_filter_outside_the_list_is_added() {
        let options = dict(vec![
            ("filters", variant(vec![images()])),
            ("current_filter", variant(text())),
        ]);
        let spec = Spec::from_options(Mode::Save, "t".into(), &options);
        assert_eq!(spec.filters.len(), 2);
        assert_eq!(spec.current_filter, 1);
        let alone = dict(vec![("current_filter", variant(text()))]);
        let spec = Spec::from_options(Mode::Save, "t".into(), &alone);
        assert_eq!((spec.filters.len(), spec.current_filter), (1, 0));
    }

    #[test]
    fn choices_are_combos_or_check_boxes() {
        let combo = (
            "enc".to_owned(),
            "Encoding".to_owned(),
            vec![
                ("utf8".to_owned(), "UTF-8".to_owned()),
                ("l1".to_owned(), "Latin-1".to_owned()),
            ],
            "l1".to_owned(),
        );
        let check = (
            "ro".to_owned(),
            "Read only".to_owned(),
            Vec::<(String, String)>::new(),
            "true".to_owned(),
        );
        let stale = (
            "x".to_owned(),
            "X".to_owned(),
            vec![("a".to_owned(), "A".to_owned())],
            "gone".to_owned(),
        );
        let options = dict(vec![("choices", variant(vec![combo, check, stale]))]);
        let spec = Spec::from_options(Mode::Save, "t".into(), &options);
        let answers: Vec<_> = spec.choices.iter().map(Choice::answer).collect();
        assert_eq!(
            answers,
            [
                ("enc".to_owned(), "l1".to_owned()),
                ("ro".to_owned(), "true".to_owned()),
                ("x".to_owned(), "a".to_owned()),
            ]
        );
    }

    #[test]
    fn names_folders_and_files_are_read() {
        let options = dict(vec![
            ("accept_label", variant("_Export".to_owned())),
            ("current_name", variant("doc.txt".to_owned())),
            ("current_folder", variant(b"/home/me\0".to_vec())),
            ("current_file", variant(b"/home/me/doc.txt\0".to_vec())),
            (
                "files",
                variant(vec![b"a.txt\0".to_vec(), b"../b\0".to_vec()]),
            ),
        ]);
        let spec = Spec::from_options(Mode::SaveFiles, "t".into(), &options);
        assert_eq!(spec.accept_label.as_deref(), Some("Export"));
        assert_eq!(spec.current_name.as_deref(), Some("doc.txt"));
        assert_eq!(spec.current_folder, Some(PathBuf::from("/home/me")));
        assert_eq!(spec.current_file, Some(PathBuf::from("/home/me/doc.txt")));
        assert_eq!(spec.files, ["a.txt", "b"].map(OsString::from));
    }

    #[test]
    fn requested_names_that_are_not_utf8_are_kept() {
        let options = dict(vec![("files", variant(vec![b"caf\xe9.jpg\0".to_vec()]))]);
        let spec = Spec::from_options(Mode::SaveFiles, "t".into(), &options);
        assert_eq!(spec.files[0].as_encoded_bytes(), b"caf\xe9.jpg");
    }

    #[test]
    fn a_proposed_name_cannot_carry_a_path() {
        let name = |raw: &str| {
            let options = dict(vec![("current_name", variant(raw.to_owned()))]);
            Spec::from_options(Mode::Save, "t".into(), &options).current_name
        };
        assert_eq!(
            name("../../.config/autostart/x.desktop").as_deref(),
            Some("x.desktop")
        );
        assert_eq!(name("/etc/cron.d/job").as_deref(), Some("job"));
        assert_eq!(name("dir/sub/").as_deref(), Some("sub"));
        assert_eq!(name("a b.txt").as_deref(), Some("a b.txt"));
        assert_eq!(name(".."), None);
        assert_eq!(name("x/.."), None);
        assert_eq!(name("/"), None);
    }

    #[test]
    fn results_carry_uris_choices_filter_and_writable() {
        let options = dict(vec![
            ("filters", variant(vec![images(), text()])),
            (
                "choices",
                variant(vec![(
                    "ro".to_owned(),
                    "R".to_owned(),
                    Vec::<(String, String)>::new(),
                    "false".to_owned(),
                )]),
            ),
        ]);
        let spec = Spec::from_options(
            Mode::Open {
                multiple: false,
                directory: false,
            },
            "t".into(),
            &options,
        );
        let answer = Answer {
            paths: vec![PathBuf::from("/tmp/a b.png")],
            folder: PathBuf::from("/tmp"),
            choices: vec![("ro".into(), "true".into())],
            filter: Some(0),
            writable: Some(false),
        };
        let results = results(&spec, answer);
        let uris: Vec<String> = results["uris"].try_clone().unwrap().try_into().unwrap();
        assert_eq!(uris, ["file:///tmp/a%20b.png"]);
        let choices: Vec<(String, String)> =
            results["choices"].try_clone().unwrap().try_into().unwrap();
        assert_eq!(choices, [("ro".to_owned(), "true".to_owned())]);
        let filter: WireFilter = results["current_filter"]
            .try_clone()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(filter, images());
        let writable: bool = results["writable"].try_clone().unwrap().try_into().unwrap();
        assert!(!writable);
    }

    #[test]
    fn results_leave_out_what_was_not_asked() {
        let spec = Spec::from_options(Mode::Save, "t".into(), &Dict::new());
        let answer = Answer {
            paths: vec![PathBuf::from("/tmp/x")],
            folder: PathBuf::from("/tmp"),
            choices: Vec::new(),
            filter: None,
            writable: None,
        };
        let results = results(&spec, answer);
        assert_eq!(results.len(), 1);
        assert!(results.contains_key("uris"));
    }
}
