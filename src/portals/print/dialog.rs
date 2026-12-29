//! The print dialog: destination, copies, pages, paper, orientation, scale, two-sided,
//! colour and the printer's own options (quality, resolution, media type, tray, output bin).
//!
//! Printers come from CUPS; what each one can do is asked for the first time it is
//! selected, so opening the dialog does not wait for slow network printers. A "Print to
//! File" destination stands in when the app supports file output.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use gpui::{
    Context, Div, ElementId, Entity, FocusHandle, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement,
    Styled, Subscription, Window, div, prelude::FluentBuilder, px,
};

use super::{
    cups::{self, Caps, Choice, Duplex, Listing, Media, Printer, Problem, State},
    job::{
        Destination, FileFormat, Initial, Job, Margins, Orientation, PagesMode, PaperHint,
        Selected, format_ranges, format_scale, parse_ranges, parse_scale,
    },
};
use crate::{
    bridge::unblock,
    dialog::{self, Cancel, Confirm, Reply},
    input::{self, InputState, TextChanged},
    portals::file_chooser::places::parse_user_dirs,
    theme::Theme,
    widgets::{self, Kind, Mirrored},
};

/// Everything the dialog needs to open.
pub struct Spec {
    pub title: String,
    pub requester: Option<String>,
    pub accept_label: String,
    pub initial: Initial,
    /// Formats the app can write to a file; empty disables printing to a file.
    pub file_formats: Vec<FileFormat>,
    pub has_current_page: bool,
    pub has_selected_pages: bool,
    pub listing: Listing,
}

#[derive(Clone)]
enum Entry {
    Printer(Printer),
    File,
}

/// A printer's capabilities, once asked for.
enum Loaded {
    Loading,
    Ready(Caps),
}

/// The entry to start on: the app's printer (never the file destination), else the default one, else the first, else
/// the file destination.
fn initial_selection(entries: &[Entry], wanted: Option<&str>) -> Option<usize> {
    let position = |f: &dyn Fn(&Entry) -> bool| entries.iter().position(f);
    wanted
        .and_then(|name| {
            // The app may not start the dialog on the file destination: a stray Enter
            // would then write a file.
            position(&|e| matches!(e, Entry::Printer(p) if p.name == name))
        })
        .or_else(|| position(&|e| matches!(e, Entry::Printer(p) if p.is_default)))
        .or_else(|| position(&|e| matches!(e, Entry::Printer(_))))
        .or_else(|| position(&|e| matches!(e, Entry::File)))
}

/// A file name from a document title.
fn file_stem(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| if c == '/' || c.is_control() { '-' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.');
    if cleaned.is_empty() {
        rust_i18n::t!("print.document").into_owned()
    } else {
        cleaned.into()
    }
}

/// The name the dialog proposes for the output file. Only a name is taken from the app, and
/// it is never hidden and always carries the format's extension, so that an app cannot
/// prefill a file a shell or the session would run.
fn output_name(
    path: Option<&Path>,
    basename: Option<&str>,
    title: &str,
    format: FileFormat,
) -> String {
    let wanted = path
        .and_then(Path::file_name)
        .or_else(|| basename.and_then(|b| Path::new(b).file_name()))
        .map(|n| n.to_string_lossy());
    with_extension(&file_stem(wanted.as_deref().unwrap_or(title)), format)
}

/// The user's documents folder as `user-dirs.dirs` names it, else `~/Documents`, else home.
fn documents_dir(user_dirs: &str, home: &Path) -> PathBuf {
    parse_user_dirs(user_dirs, home)
        .into_iter()
        .find_map(|(key, path)| (key == "DOCUMENTS").then_some(path))
        .into_iter()
        .chain([home.join("Documents")])
        .find(|d| d.is_dir())
        .unwrap_or_else(|| home.to_path_buf())
}

/// `~/…` and relative names made absolute against the user's folder.
fn expand_path(text: &str, home: &Path) -> PathBuf {
    let text = text.trim();
    if text == "~" {
        home.to_path_buf()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home.join(rest)
    } else {
        let path = PathBuf::from(text);
        if path.is_absolute() {
            path
        } else {
            home.join(path)
        }
    }
}

/// Swaps a known output extension for the new format's, else appends it.
fn with_extension(text: &str, format: FileFormat) -> String {
    let stem = FileFormat::ALL
        .iter()
        .find_map(|f| {
            text.strip_suffix(&format!(".{}", f.extension()))
                .map(str::to_string)
        })
        .unwrap_or_else(|| text.to_string());
    if stem.is_empty() || stem.ends_with('/') {
        text.to_string()
    } else {
        format!("{stem}.{}", format.extension())
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// A paper size for display: inches for US sizes, millimetres otherwise.
fn size_label(media: &Media) -> Option<String> {
    let (w, h) = media.size?;
    let trim = |v: f64| {
        let s = format!("{v:.1}");
        s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
    };
    Some(if media.pwg.starts_with("na_") {
        let inch = |v: f64| {
            let s = format!("{:.2}", v / 25.4);
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        };
        format!("{} × {} in", inch(w), inch(h))
    } else {
        format!("{} × {} mm", trim(w), trim(h))
    })
}

pub struct PrintDialog {
    focus: FocusHandle,
    title: String,
    requester: Option<String>,
    accept_label: String,
    has_current_page: bool,
    has_selected_pages: bool,
    problem: Option<Problem>,
    entries: Vec<Entry>,
    selected: Option<usize>,
    caps: HashMap<String, Loaded>,
    standard: Caps,
    home: PathBuf,

    copies: Entity<InputState>,
    ranges: Entity<InputState>,
    path: Entity<InputState>,
    scale: Entity<InputState>,
    collate: bool,
    pages: PagesMode,
    orientation: Orientation,
    /// The paper the user or the app asked for.
    paper: Option<PaperHint>,
    /// `None` until the user chooses: the printer's default applies.
    duplex: Option<Duplex>,
    color: Option<bool>,
    format: FileFormat,
    file_formats: Vec<FileFormat>,
    paper_open: bool,
    /// The printer option whose list is open.
    choice_open: Option<usize>,
    /// What the user (or the app) picked for the printer's own options, by option name. A
    /// pick counts only while the selected printer advertises it.
    picked: std::collections::BTreeMap<String, String>,
    margins: Margins,
    extra: std::collections::BTreeMap<String, String>,

    paper_scroll: ScrollHandle,
    body_scroll: ScrollHandle,
    reply: Reply<Job>,
    _subscriptions: Vec<Subscription>,
}

impl PrintDialog {
    pub fn new(spec: Spec, reply: Reply<Job>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let Spec {
            title,
            requester,
            accept_label,
            initial,
            file_formats,
            has_current_page,
            has_selected_pages,
            listing,
        } = spec;
        let home = home_dir();
        let mut entries: Vec<Entry> = listing.printers.into_iter().map(Entry::Printer).collect();
        if !file_formats.is_empty() {
            entries.push(Entry::File);
        }
        let selected = initial_selection(&entries, initial.printer.as_deref());
        let format = initial
            .file_format
            .filter(|f| file_formats.contains(f))
            .or(file_formats.first().copied())
            .unwrap_or(FileFormat::Pdf);

        // Never a folder from the app: the file lands in the user's own documents folder
        // unless they say otherwise.
        let path_text = {
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".config"));
            let user_dirs =
                std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
            let name = output_name(
                initial.file_path.as_deref(),
                initial.basename.as_deref(),
                &title,
                format,
            );
            documents_dir(&user_dirs, &home)
                .join(name)
                .to_string_lossy()
                .into_owned()
        };
        let ranges_text = initial
            .ranges
            .as_deref()
            .map(format_ranges)
            .unwrap_or_default();
        let pages = match initial.pages {
            PagesMode::Current if !has_current_page => PagesMode::All,
            PagesMode::Selection if !has_selected_pages => PagesMode::All,
            mode => mode,
        };

        let copies = input::new_state_with(&initial.copies.to_string(), cx);
        let ranges = input::new_state_with(&ranges_text, cx);
        let path = input::new_state_with(&path_text, cx);
        let scale = input::new_state_with(&format_scale(initial.scale), cx);
        let subscriptions = [&copies, &ranges, &path, &scale]
            .into_iter()
            .map(|state| cx.subscribe(state, |_, _, _: &TextChanged, cx| cx.notify()))
            .collect();

        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut dialog = Self {
            focus,
            title,
            requester,
            accept_label,
            has_current_page,
            has_selected_pages,
            problem: listing.problem,
            entries,
            selected,
            caps: HashMap::new(),
            standard: Caps::standard(),
            home,
            copies,
            ranges,
            path,
            scale,
            collate: initial.collate,
            pages,
            orientation: initial.orientation,
            paper: initial.paper,
            duplex: initial.duplex,
            color: initial.color,
            format,
            file_formats,
            paper_open: false,
            choice_open: None,
            picked: initial.options,
            margins: initial.margins,
            extra: initial.extra,
            paper_scroll: ScrollHandle::new(),
            body_scroll: ScrollHandle::new(),
            reply,
            _subscriptions: subscriptions,
        };
        dialog.load_caps(cx);
        dialog
    }

    /// Asks CUPS what the selected printer can do, unless that is known already.
    fn load_caps(&mut self, cx: &mut Context<Self>) {
        let Some(Entry::Printer(printer)) = self.selected.and_then(|i| self.entries.get(i)) else {
            return;
        };
        if self.caps.contains_key(&printer.name) {
            return;
        }
        let name = printer.name.clone();
        self.caps.insert(name.clone(), Loaded::Loading);
        cx.spawn(async move |this, cx| {
            let asked = name.clone();
            let caps = unblock(move || cups::fetch_caps(&asked)).await;
            let _ = this.update(cx, |this, cx| {
                this.caps.insert(name, Loaded::Ready(caps));
                cx.notify();
            });
        })
        .detach();
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = Some(index);
        self.paper_open = false;
        self.choice_open = None;
        self.load_caps(cx);
        cx.notify();
    }

    fn selected_entry(&self) -> Option<&Entry> {
        self.selected.and_then(|i| self.entries.get(i))
    }

    fn printer_caps(&self) -> Option<&Caps> {
        match self.selected_entry()? {
            Entry::Printer(p) => match self.caps.get(&p.name)? {
                Loaded::Ready(caps) => Some(caps),
                Loaded::Loading => None,
            },
            Entry::File => None,
        }
    }

    fn loading(&self) -> bool {
        matches!(
            self.selected_entry(),
            Some(Entry::Printer(p)) if matches!(self.caps.get(&p.name), None | Some(Loaded::Loading))
        )
    }

    fn is_file(&self) -> bool {
        matches!(self.selected_entry(), Some(Entry::File))
    }

    /// The paper sizes on offer: the printer's, or the standard ones.
    fn media_source(&self) -> (&[Media], usize) {
        match self.printer_caps() {
            Some(c) if !c.media.is_empty() => (&c.media, c.default_media),
            _ => (&self.standard.media, self.standard.default_media),
        }
    }

    fn media_index(&self) -> usize {
        let (list, default) = self.media_source();
        self.paper
            .as_ref()
            .and_then(|hint| hint.position(list))
            .unwrap_or(default)
            .min(list.len().saturating_sub(1))
    }

    fn duplex_support(&self) -> Option<Duplex> {
        self.printer_caps()
            .and_then(|c| c.duplex)
            .map(|default| self.duplex.unwrap_or(default))
    }

    fn color_support(&self) -> Option<(&cups::ColorCaps, bool)> {
        self.printer_caps()
            .and_then(|c| c.color.as_ref())
            .map(|cc| (cc, self.color.unwrap_or(cc.default_color)))
    }

    /// The printer's own options and the value each is set to.
    fn choices(&self) -> Vec<(&Choice, usize)> {
        self.printer_caps()
            .map(|caps| {
                caps.options
                    .iter()
                    .map(|choice| {
                        let value = self
                            .picked
                            .get(&choice.name)
                            .and_then(|v| choice.position(v))
                            .unwrap_or(choice.default);
                        (choice, value)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn scale_value(&self, cx: &gpui::App) -> Option<f64> {
        parse_scale(&input::text(&self.scale, cx))
    }

    fn copies_value(&self, cx: &gpui::App) -> Option<u32> {
        input::text(&self.copies, cx)
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|c| (1..=999).contains(c))
    }

    fn file_path(&self, cx: &gpui::App) -> Option<PathBuf> {
        let text = input::text(&self.path, cx);
        if text.trim().is_empty() {
            return None;
        }
        let path = expand_path(&text, &self.home);
        // The name must say a file, and its folder must exist.
        let named = path.file_name().is_some() && !text.trim().ends_with('/');
        (named && path.parent().is_some_and(Path::is_dir)).then_some(path)
    }

    /// The job the dialog stands for, or `None` while something is missing or invalid.
    fn build(&self, cx: &gpui::App) -> Option<Job> {
        let entry = self.selected_entry()?;
        let (list, _) = self.media_source();
        let media = list.get(self.media_index())?.clone();
        let mut job = Job {
            destination: Destination::File {
                format: self.format,
                path: PathBuf::new(),
            },
            copies: 1,
            collate: true,
            pages: PagesMode::All,
            ranges: Vec::new(),
            orientation: self.orientation,
            media,
            lp_media: None,
            duplex: None,
            color: self.color.unwrap_or(true),
            color_option: None,
            margins: self.margins,
            scale: self.scale_value(cx)?,
            options: Vec::new(),
            extra: self.extra.clone(),
        };
        match entry {
            Entry::File => {
                job.destination = Destination::File {
                    format: self.format,
                    path: self.file_path(cx)?,
                };
            }
            Entry::Printer(printer) => {
                if self.loading() {
                    return None;
                }
                job.destination = Destination::Printer(printer.name.clone());
                job.copies = self.copies_value(cx)?;
                job.collate = self.collate;
                job.pages = self.pages;
                if self.pages == PagesMode::Ranges {
                    job.ranges = parse_ranges(&input::text(&self.ranges, cx))?;
                }
                let caps = self.printer_caps();
                job.lp_media = caps
                    .filter(|c| !c.media.is_empty())
                    .map(|_| job.media.value.clone());
                job.duplex = self.duplex_support();
                job.options = self
                    .choices()
                    .into_iter()
                    .map(|(choice, value)| Selected {
                        name: choice.name.clone(),
                        value: choice.values[value].clone(),
                        role: choice.role,
                        is_default: value == choice.default,
                    })
                    .collect();

                if let Some((cc, color)) = self.color_support() {
                    job.color = color;
                    job.color_option = if color { &cc.color } else { &cc.mono }
                        .clone()
                        .map(|value| (cc.option.clone(), value));
                }
            }
        }
        // The printer's own limits beat the margins the app held from an earlier setup.
        if let Some(upright) = job.media.margins {
            job.margins = upright.oriented(job.orientation);
        }
        Some(job)
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(job) = self.build(cx) {
            self.reply.send(job, window);
        }
    }

    fn step_copies(&mut self, delta: i32, cx: &mut Context<Self>) {
        let current = self.copies_value(cx).unwrap_or(1) as i32;
        let next = (current + delta).clamp(1, 999);
        input::set_text(&self.copies, &next.to_string(), cx);
        cx.notify();
    }

    fn choose_paper(&mut self, index: usize, cx: &mut Context<Self>) {
        let (list, _) = self.media_source();
        if let Some(m) = list.get(index) {
            self.paper = Some(PaperHint {
                ppd: Some(m.value.clone()),
                pwg: Some(m.pwg.clone()),
                size: m.size,
            });
        }
        self.paper_open = false;
        cx.notify();
    }

    fn choose_option(&mut self, option: usize, value: usize, cx: &mut Context<Self>) {
        let picked = self
            .choices()
            .get(option)
            .and_then(|(choice, _)| Some((choice.name.clone(), choice.values.get(value)?.clone())));
        if let Some((name, value)) = picked {
            self.picked.insert(name, value);
        }
        self.choice_open = None;
        cx.notify();
    }

    fn choose_format(&mut self, format: FileFormat, cx: &mut Context<Self>) {
        let text = input::text(&self.path, cx);
        input::set_text(&self.path, &with_extension(&text, format), cx);
        self.format = format;
        cx.notify();
    }

    fn subtitle(&self) -> Option<SharedString> {
        self.requester.as_ref().map(|r| {
            rust_i18n::t!("print.requested_by", app = r)
                .into_owned()
                .into()
        })
    }

    /// The text of the list when no destination can be chosen.
    fn empty_message(&self) -> String {
        match self.problem {
            Some(Problem::NotInstalled) => rust_i18n::t!("print.not_installed"),
            Some(Problem::Unreachable) => rust_i18n::t!("print.unreachable"),
            None => rust_i18n::t!("print.no_printers"),
        }
        .into_owned()
    }
}

/// A row of mutually exclusive choices.
fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    items: Vec<(String, T)>,
    selected: T,
    set: fn(&mut PrintDialog, T, &mut Context<PrintDialog>),
    t: &Theme,
    cx: &mut Context<PrintDialog>,
) -> Div {
    widgets::segmented(t).children(items.into_iter().enumerate().map(|(i, (label, value))| {
        widgets::segment((id, i), label, value == selected, t)
            .on_click(cx.listener(move |this, _, _, cx| set(this, value, cx)))
    }))
}

/// A form line: a label and its control.
fn line(label: impl Into<SharedString>, control: impl IntoElement, t: &Theme) -> Div {
    div()
        .flex()
        .mirrored()
        .items_center()
        .gap_3()
        .min_h(px(32.0))
        .child(
            div()
                .w(px(104.0))
                .flex_none()
                .text_sm()
                .text_color(t.fg)
                .child(label.into()),
        )
        .child(
            div()
                .flex()
                .mirrored()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(control),
        )
}

/// The closed face of a drop-down: the current choice, an optional detail and a chevron.
fn dropdown(
    id: impl Into<ElementId>,
    text: String,
    detail: Option<String>,
    open: bool,
    t: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .mirrored()
        .flex_1()
        .items_center()
        .justify_between()
        .h(px(32.0))
        .px_3()
        .rounded_md()
        .bg(t.surface)
        .border_1()
        .border_color(if open { t.accent } else { t.border })
        .cursor_pointer()
        .child(
            div()
                .flex()
                .mirrored()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(div().text_sm().text_color(t.fg).truncate().child(text))
                .children(detail.map(|d| div().map(widgets::small).text_color(t.muted).child(d))),
        )
        .child(widgets::icon("print-chevron-down", 14.0, t.muted))
}

/// The frame around a text field, in the error colour while its text is invalid.
fn input_box(invalid: bool, t: &Theme) -> Div {
    widgets::field_frame(false, t).when(invalid, |d| d.border_color(t.error))
}

fn section(title: String, t: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(widgets::label(title, t))
}

impl Render for PrintDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::get(cx);
        let job = self.build(cx);
        let is_file = self.is_file();
        let loading = self.loading();

        // Destinations
        let destinations = self.entries.iter().cloned().enumerate().map(|(i, entry)| {
            let selected = self.selected == Some(i);
            let (icon, title, detail, state, is_default) = match &entry {
                Entry::Printer(p) => {
                    let title = p.description.clone().unwrap_or_else(|| p.name.clone());
                    let detail = [
                        p.description.is_some().then(|| p.name.clone()),
                        p.location.clone(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ");
                    ("print-printer", title, detail, p.state, p.is_default)
                }
                Entry::File => (
                    "print-file",
                    rust_i18n::t!("print.to_file").into_owned(),
                    rust_i18n::t!("print.to_file_detail").into_owned(),
                    State::Idle,
                    false,
                ),
            };
            let (row_fg, row_muted) = (t.fg, t.muted);
            let status = match state {
                State::Idle => None,
                State::Printing => Some((rust_i18n::t!("print.printing").into_owned(), row_muted)),
                State::Paused => Some((
                    rust_i18n::t!("print.paused").into_owned(),
                    t.in_list(t.warning),
                )),
            };
            widgets::row(("destination", i), selected, &t)
                .child(widgets::icon(icon, 20.0, row_muted))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().text_color(row_fg).truncate().child(title))
                        .when(!detail.is_empty(), |d| {
                            d.child(
                                div()
                                    .map(widgets::small)
                                    .text_color(row_muted)
                                    .truncate()
                                    .child(detail),
                            )
                        }),
                )
                .children(
                    status.map(|(text, color)| {
                        div().map(widgets::small).text_color(color).child(text)
                    }),
                )
                .when(is_default, |r| {
                    r.child(
                        div()
                            .map(widgets::small)
                            .text_color(row_muted)
                            .child(rust_i18n::t!("print.default").into_owned()),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| this.select(i, cx)))
        });
        let destination_rows = div()
            .id("destinations")
            .flex()
            .flex_col()
            .gap_1()
            .px_1()
            .max_h(px(290.0))
            .overflow_y_scroll()
            .children(destinations)
            .when(
                self.entries.iter().all(|e| matches!(e, Entry::File)),
                |list| {
                    list.child(
                        div()
                            .flex()
                            .mirrored()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .child(widgets::icon("warning", 16.0, t.warning))
                            .child(widgets::note(self.empty_message(), &t)),
                    )
                },
            );
        let destination_list = widgets::list_box(&t).child(destination_rows);
        let destination =
            section(rust_i18n::t!("print.destination").into_owned(), &t).child(destination_list);

        // Where the output goes, or how many copies of which pages
        let job_section = if is_file {
            let path = self.file_path(cx);
            let typed = !input::text(&self.path, cx).trim().is_empty();
            let exists = path.as_ref().is_some_and(|p| p.exists());
            let format = segmented(
                "format",
                self.file_formats
                    .iter()
                    .map(|f| (f.label().to_owned(), *f))
                    .collect(),
                self.format,
                |this, f, cx| this.choose_format(f, cx),
                &t,
                cx,
            );
            section(rust_i18n::t!("print.output").into_owned(), &t)
                .when(self.file_formats.len() > 1, |s| {
                    s.child(line(rust_i18n::t!("print.format").into_owned(), format, &t))
                })
                .child(line(
                    rust_i18n::t!("print.save_as").into_owned(),
                    input_box(typed && path.is_none(), &t)
                        .flex_1()
                        .child(input::field(
                            "print-path",
                            &self.path,
                            rust_i18n::t!("print.file_name").into_owned(),
                            &t,
                        )),
                    &t,
                ))
                .when(typed && path.is_none(), |s| {
                    s.child(widgets::note(
                        rust_i18n::t!("print.no_folder").into_owned(),
                        &t,
                    ))
                })
                .when(exists, |s| {
                    s.child(widgets::note(
                        rust_i18n::t!("print.replace").into_owned(),
                        &t,
                    ))
                })
        } else {
            let copies = self.copies_value(cx);
            let stepper =
                |id: &'static str, icon: &'static str, delta: i32, cx: &mut Context<Self>| {
                    div()
                        .id(id)
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(px(32.0))
                        .rounded_md()
                        .bg(t.hover)
                        .cursor_pointer()
                        .child(widgets::icon(icon, 14.0, t.fg))
                        .on_click(cx.listener(move |this, _, _, cx| this.step_copies(delta, cx)))
                };
            let mut pages = vec![
                (rust_i18n::t!("print.all").into_owned(), PagesMode::All),
                (
                    rust_i18n::t!("print.pages_range").into_owned(),
                    PagesMode::Ranges,
                ),
            ];
            if self.has_current_page {
                pages.insert(
                    1,
                    (
                        rust_i18n::t!("print.current").into_owned(),
                        PagesMode::Current,
                    ),
                );
            }
            if self.has_selected_pages {
                pages.insert(
                    pages.len() - 1,
                    (
                        rust_i18n::t!("print.selection").into_owned(),
                        PagesMode::Selection,
                    ),
                );
            }
            let ranges_invalid = self.pages == PagesMode::Ranges
                && parse_ranges(&input::text(&self.ranges, cx)).is_none();
            section(rust_i18n::t!("print.copies_and_pages").into_owned(), &t)
                .child(line(
                    rust_i18n::t!("print.copies").into_owned(),
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(stepper("copies-less", "print-minus", -1, cx))
                        .child(
                            input_box(copies.is_none(), &t)
                                .w(px(72.0))
                                .child(input::field("print-copies", &self.copies, "1", &t)),
                        )
                        .child(stepper("copies-more", "print-plus", 1, cx)),
                    &t,
                ))
                .when(copies.is_some_and(|c| c > 1), |s| {
                    s.child(line(
                        rust_i18n::t!("print.order").into_owned(),
                        div()
                            .id("collate")
                            .flex()
                            .mirrored()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .child(widgets::checkbox("collate-box", self.collate, &t))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(t.fg)
                                    .child(rust_i18n::t!("print.collate").into_owned()),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.collate = !this.collate;
                                cx.notify();
                            })),
                        &t,
                    ))
                })
                .child(line(
                    rust_i18n::t!("print.pages").into_owned(),
                    segmented(
                        "pages",
                        pages,
                        self.pages,
                        |this, mode, cx| {
                            this.pages = mode;
                            cx.notify();
                        },
                        &t,
                        cx,
                    ),
                    &t,
                ))
                .when(self.pages == PagesMode::Ranges, |s| {
                    s.child(line(
                        "",
                        input_box(ranges_invalid, &t).flex_1().child(input::field(
                            "print-ranges",
                            &self.ranges,
                            rust_i18n::t!("print.ranges_example").into_owned(),
                            &t,
                        )),
                        &t,
                    ))
                })
        };

        // Paper, orientation and the printer's own options
        let (media_list, _) = self.media_source();
        let media_index = self.media_index();
        let current_media = media_list.get(media_index).cloned();
        let paper_options: Vec<Media> = if self.paper_open {
            media_list.to_vec()
        } else {
            Vec::new()
        };
        let paper_select = dropdown(
            "paper-select",
            current_media
                .as_ref()
                .map(|m| m.label.clone())
                .unwrap_or_default(),
            current_media.as_ref().and_then(size_label),
            self.paper_open,
            &t,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.paper_open = !this.paper_open;
            this.choice_open = None;
            if this.paper_open {
                let index = this.media_index();
                this.paper_scroll.scroll_to_item(index);
            }
            cx.notify();
        }));
        let paper_list = widgets::list_box(&t)
            .id("paper-list")
            .flex()
            .flex_col()
            .max_h(px(180.0))
            .overflow_y_scroll()
            .track_scroll(&self.paper_scroll)
            .px_1()
            .children(paper_options.into_iter().enumerate().map(|(i, media)| {
                let chosen = i == media_index;
                widgets::row(("paper", i), chosen, &t)
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(t.fg)
                            .child(media.label.clone()),
                    )
                    .children(
                        size_label(&media)
                            .map(|s| div().map(widgets::small).text_color(t.muted).child(s)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.choose_paper(i, cx)))
            }));

        let orientation = segmented(
            "orientation",
            vec![
                (rust_i18n::t!("print.portrait").into_owned(), false),
                (rust_i18n::t!("print.landscape").into_owned(), true),
            ],
            self.orientation.is_landscape(),
            |this, landscape, cx| {
                this.orientation = this.orientation.with_landscape(landscape);
                cx.notify();
            },
            &t,
            cx,
        );

        let mut options = section(rust_i18n::t!("print.paper_and_options").into_owned(), &t)
            .child(line(
                rust_i18n::t!("print.paper_size").into_owned(),
                paper_select,
                &t,
            ))
            .when(self.paper_open, |s| s.child(paper_list))
            .child(line(
                rust_i18n::t!("print.orientation").into_owned(),
                orientation,
                &t,
            ))
            .child(line(
                rust_i18n::t!("print.scale").into_owned(),
                div()
                    .flex()
                    .mirrored()
                    .items_center()
                    .gap_2()
                    .child(
                        input_box(self.scale_value(cx).is_none(), &t)
                            .w(px(72.0))
                            .child(input::field("print-scale", &self.scale, "100", &t)),
                    )
                    .child(div().text_sm().text_color(t.muted).child("%")),
                &t,
            ));
        if loading {
            options = options.child(widgets::note(
                rust_i18n::t!("print.loading").into_owned(),
                &t,
            ));
        }
        if let Some(mode) = self.duplex_support() {
            options = options.child(line(
                rust_i18n::t!("print.two_sided").into_owned(),
                segmented(
                    "duplex",
                    vec![
                        (rust_i18n::t!("print.off").into_owned(), Duplex::Simplex),
                        (
                            rust_i18n::t!("print.long_edge").into_owned(),
                            Duplex::Horizontal,
                        ),
                        (
                            rust_i18n::t!("print.short_edge").into_owned(),
                            Duplex::Vertical,
                        ),
                    ],
                    mode,
                    |this, d, cx| {
                        this.duplex = Some(d);
                        cx.notify();
                    },
                    &t,
                    cx,
                ),
                &t,
            ));
        }
        if let Some((_, color)) = self.color_support() {
            options = options.child(line(
                rust_i18n::t!("print.colour").into_owned(),
                segmented(
                    "color",
                    vec![
                        (rust_i18n::t!("print.colour").into_owned(), true),
                        (rust_i18n::t!("print.black_white").into_owned(), false),
                    ],
                    color,
                    |this, c, cx| {
                        this.color = Some(c);
                        cx.notify();
                    },
                    &t,
                    cx,
                ),
                &t,
            ));
        }
        for (i, (choice, value)) in self.choices().into_iter().enumerate() {
            let open = self.choice_open == Some(i);
            options = options.child(line(
                choice.label.clone(),
                dropdown(
                    ("choice", i),
                    choice.value_label(&choice.values[value]),
                    None,
                    open,
                    &t,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.choice_open = if this.choice_open == Some(i) {
                        None
                    } else {
                        Some(i)
                    };
                    this.paper_open = false;
                    cx.notify();
                })),
                &t,
            ));
            if open {
                options = options.child(widgets::list_box(&t).flex().flex_col().px_1().children(
                    choice.values.iter().enumerate().map(|(v, name)| {
                        widgets::row(("choice-value", v), v == value, &t)
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .text_color(t.fg)
                                    .child(choice.value_label(name)),
                            )
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.choose_option(i, v, cx)),
                            )
                    }),
                ));
            }
        }
        let paused =
            matches!(self.selected_entry(), Some(Entry::Printer(p)) if p.state == State::Paused);
        if paused {
            options = options.child(widgets::note(
                rust_i18n::t!("print.paused_note").into_owned(),
                &t,
            ));
        }

        let body = div()
            .id("print-body")
            .flex()
            .flex_col()
            .gap_4()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.body_scroll)
            .child(destination)
            .when(self.selected.is_some(), |b| {
                b.child(job_section).child(options)
            });

        let can_print = job.is_some();
        dialog::root(&self.focus, &t)
            .on_action(cx.listener(|this, _: &Cancel, window, _| this.reply.cancel(window)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                // Enter never overwrites: replacing a file takes a click on the button.
                if this.is_file() && this.file_path(cx).is_some_and(|p| p.exists()) {
                    return;
                }
                this.confirm(window, cx)
            }))
            .child(dialog::header(
                Some(widgets::icon("print-printer", 28.0, t.accent).into_any_element()),
                self.title.clone(),
                self.subtitle(),
                &t,
            ))
            .child(dialog::body().child(body))
            .child(
                dialog::footer(&t)
                    .child(
                        widgets::button(
                            "cancel",
                            rust_i18n::t!("common.cancel").into_owned(),
                            Kind::Secondary,
                            false,
                            &t,
                        )
                        .on_click(cx.listener(|this, _, window, _| this.reply.cancel(window))),
                    )
                    .child(
                        widgets::button(
                            "print",
                            self.accept_label.clone(),
                            Kind::Primary,
                            !can_print,
                            &t,
                        )
                        .when(can_print, |b| {
                            b.on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx)))
                        }),
                    ),
            )
            .font_weight(FontWeight::NORMAL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portals::print::job::FILE_PRINTER;

    fn printer(name: &str, is_default: bool) -> Entry {
        Entry::Printer(Printer {
            name: name.into(),
            description: None,
            location: None,
            state: State::Idle,
            is_default,
        })
    }

    #[test]
    fn starts_on_the_apps_printer_then_the_default() {
        let entries = [printer("A", false), printer("B", true), Entry::File];
        assert_eq!(initial_selection(&entries, Some("A")), Some(0));
        assert_eq!(initial_selection(&entries, Some("Gone")), Some(1));
        assert_eq!(initial_selection(&entries, None), Some(1));
        assert_eq!(initial_selection(&entries, Some(FILE_PRINTER)), Some(1));
        let no_default = [printer("A", false), printer("B", false)];
        assert_eq!(initial_selection(&no_default, None), Some(0));
        assert_eq!(initial_selection(&[Entry::File], None), Some(0));
        assert_eq!(
            initial_selection(&[Entry::File], Some(FILE_PRINTER)),
            Some(0)
        );
        assert_eq!(initial_selection(&[], None), None);
    }

    #[test]
    fn output_paths_are_made_absolute() {
        let home = Path::new("/home/me");
        assert_eq!(expand_path("~/a.pdf", home), Path::new("/home/me/a.pdf"));
        assert_eq!(expand_path("a.pdf", home), Path::new("/home/me/a.pdf"));
        assert_eq!(expand_path(" /tmp/a.pdf ", home), Path::new("/tmp/a.pdf"));
        assert_eq!(expand_path("~", home), home);
    }

    #[test]
    fn changing_the_format_swaps_the_extension() {
        assert_eq!(with_extension("/tmp/a.pdf", FileFormat::Ps), "/tmp/a.ps");
        assert_eq!(with_extension("/tmp/a", FileFormat::Svg), "/tmp/a.svg");
        assert_eq!(with_extension("/tmp/", FileFormat::Pdf), "/tmp/");
        assert_eq!(file_stem(" My/Doc. "), "My-Doc");
        assert_eq!(file_stem("..."), "document");
    }

    #[test]
    fn an_apps_output_name_is_visible_and_has_the_formats_extension() {
        let name = |path: &str| output_name(Some(Path::new(path)), None, "t", FileFormat::Pdf);
        assert_eq!(name("/x/.zshenv"), "zshenv.pdf");
        assert_eq!(name("/x/..bashrc"), "bashrc.pdf");
        assert_eq!(name("/x/report.ps"), "report.pdf");
        assert_eq!(
            output_name(None, Some(".profile"), "t", FileFormat::Ps),
            "profile.ps"
        );
        assert_eq!(
            output_name(None, None, "My/Doc", FileFormat::Svg),
            "My-Doc.svg"
        );
    }

    #[test]
    fn the_output_goes_to_the_users_documents_folder() {
        let home = std::env::temp_dir().join(format!("xdpg-docs-{}", std::process::id()));
        std::fs::create_dir_all(home.join("Dokumente")).unwrap();
        let dirs = "XDG_DOCUMENTS_DIR=\"$HOME/Dokumente\"\n";
        assert_eq!(documents_dir(dirs, &home), home.join("Dokumente"));
        assert_eq!(documents_dir("", &home), home);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn sizes_show_in_the_paper_systems_unit() {
        assert_eq!(
            size_label(&Media::from_value("A4")).as_deref(),
            Some("210 × 297 mm")
        );
        assert_eq!(
            size_label(&Media::from_value("Letter")).as_deref(),
            Some("8.5 × 11 in")
        );
        assert_eq!(size_label(&Media::from_value("Roll")), None);
    }
}
