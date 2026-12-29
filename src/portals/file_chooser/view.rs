//! The dialog's state and what the user can do in it. [`render`] draws it.
//!
//! One view serves all three methods. The list shows the folder `dir`, read on a thread of
//! its own; `rows` are the entries that pass the hidden-files switch and the filter, in
//! sort order; the selection is kept by file name so it survives a re-sort. The list is also
//! the Recent place, which holds files from many folders and names them by their full path
//! (`recent`), and it can be a list or a grid of previews (`grid`).

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{
    StreamExt,
    channel::mpsc::{self, UnboundedSender},
};
use gpui::{
    App, Context, Entity, FocusHandle, KeyBinding, Modifiers, RenderImage, ScrollStrategy,
    SharedString, Subscription, Task, UniformListScrollHandle, Window, actions,
};
use rust_i18n::t;

use super::{
    listing::{self, Chunk, Entry, SortKey, Want},
    mime::MimeDb,
    options::{Answer, Choice, ChoiceKind, Mode, Spec},
    paths::{self, Completion},
    places::Place,
    recent,
    thumbnails::{self, Request},
};
use crate::{
    dialog::Reply,
    input::{self, InputState, TextChanged},
};

mod render;

actions!(
    file_chooser,
    [
        FocusLocation,
        ToggleHidden,
        ParentFolder,
        NewFolder,
        RowUp,
        RowDown,
        RowPageUp,
        RowPageDown,
        RowFirst,
        RowLast,
        RowLeft,
        RowRight,
        ExtendLeft,
        ExtendRight,
        ExtendUp,
        ExtendDown,
        ExtendPageUp,
        ExtendPageDown,
        ExtendFirst,
        ExtendLast,
        SelectAll,
        Complete,
        CompletionUp,
        CompletionDown,
    ]
);

/// Key context of the dialog's root.
const CONTEXT: &str = "FileChooser";
/// Key context of the file list.
const LIST_CONTEXT: &str = "FileList";
/// Key context of the location field.
const LOCATION_CONTEXT: &str = "FileLocation";

/// How many rows Page Up and Page Down move.
const PAGE: isize = 10;
/// How long typed letters keep adding to the same search.
const TYPE_AHEAD: Duration = Duration::from_secs(1);
/// Folders larger than this are re-sorted only when they have been read completely.
const LIVE_SORT: usize = 5_000;
/// How many completions the location field offers.
pub const MAX_COMPLETIONS: usize = 8;
/// What the decoded thumbnails kept in memory may weigh in all, in bytes.
const THUMBNAIL_MEMORY: usize = 8 << 20;
/// How many rows of the grid Page Up and Page Down move.
const GRID_PAGE: isize = 3;

/// Registers the dialog's key bindings; call once at startup.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-l", FocusLocation, Some(CONTEXT)),
        KeyBinding::new("ctrl-h", ToggleHidden, Some(CONTEXT)),
        KeyBinding::new("alt-up", ParentFolder, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-n", NewFolder, Some(CONTEXT)),
        KeyBinding::new("up", RowUp, Some(LIST_CONTEXT)),
        KeyBinding::new("down", RowDown, Some(LIST_CONTEXT)),
        KeyBinding::new("pageup", RowPageUp, Some(LIST_CONTEXT)),
        KeyBinding::new("pagedown", RowPageDown, Some(LIST_CONTEXT)),
        KeyBinding::new("home", RowFirst, Some(LIST_CONTEXT)),
        KeyBinding::new("end", RowLast, Some(LIST_CONTEXT)),
        KeyBinding::new("left", RowLeft, Some(LIST_CONTEXT)),
        KeyBinding::new("right", RowRight, Some(LIST_CONTEXT)),
        KeyBinding::new("shift-left", ExtendLeft, Some(LIST_CONTEXT)),
        KeyBinding::new("shift-right", ExtendRight, Some(LIST_CONTEXT)),
        KeyBinding::new("shift-up", ExtendUp, Some(LIST_CONTEXT)),
        KeyBinding::new("shift-down", ExtendDown, Some(LIST_CONTEXT)),
        KeyBinding::new("shift-pageup", ExtendPageUp, Some(LIST_CONTEXT)),
        KeyBinding::new("shift-pagedown", ExtendPageDown, Some(LIST_CONTEXT)),
        KeyBinding::new("shift-home", ExtendFirst, Some(LIST_CONTEXT)),
        KeyBinding::new("shift-end", ExtendLast, Some(LIST_CONTEXT)),
        KeyBinding::new("ctrl-a", SelectAll, Some(LIST_CONTEXT)),
        KeyBinding::new("backspace", ParentFolder, Some(LIST_CONTEXT)),
        KeyBinding::new("tab", Complete, Some(LOCATION_CONTEXT)),
        KeyBinding::new("up", CompletionUp, Some(LOCATION_CONTEXT)),
        KeyBinding::new("down", CompletionDown, Some(LOCATION_CONTEXT)),
    ]);
}

/// What the portal hands the dialog to start from.
pub struct Setup {
    pub spec: Spec,
    pub places: Vec<Place>,
    /// The folder to open in.
    pub folder: PathBuf,
    pub home: PathBuf,
    pub db: Arc<MimeDb>,
    /// The app that asked, which sees the recent files made private to it.
    pub app_id: String,
    /// The file of recently used files.
    pub recent_file: PathBuf,
    /// The folder of the thumbnail cache.
    pub thumbnails: PathBuf,
}

/// A pop-up list that is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    Filter,
    /// The combo box of `choices[i]`.
    Choice(usize),
}

/// A question the user has to answer before the dialog can finish.
enum Prompt {
    /// The file to save already exists.
    Replace(PathBuf),
    /// Some of the files to save exist in the folder.
    ReplaceMany {
        folder: PathBuf,
        existing: Vec<OsString>,
    },
}

pub struct Chooser {
    spec: Spec,
    focus: FocusHandle,
    list_focus: FocusHandle,
    scroll: UniformListScrollHandle,
    db: Arc<MimeDb>,
    home: PathBuf,
    places: Vec<Place>,
    app_id: String,
    recent_file: PathBuf,
    thumbnail_root: PathBuf,
    thumbnails: thumbnails::Cache<Arc<RenderImage>>,

    /// The folder shown; while `recent` is set, the one shown last.
    dir: PathBuf,
    /// The Recent place is shown instead of a folder.
    recent: bool,
    /// The sort that Recent replaced with the latest first, to come back to.
    sort_before_recent: Option<(SortKey, bool)>,
    /// Previews in a grid instead of rows.
    grid: bool,
    /// How many files a line of the grid holds, from the width of the last frame.
    columns: usize,
    entries: Vec<Entry>,
    /// Indexes into `entries`: what is shown, in order.
    rows: Vec<usize>,
    loading: bool,
    /// Why the folder cannot be listed.
    read_error: Option<String>,
    /// Dropping the task stops the thread reading the previous folder.
    _reading: Option<Task<()>>,
    sort: SortKey,
    ascending: bool,
    show_hidden: bool,
    /// Index into `spec.filters`.
    filter: usize,

    /// Names of the selected entries.
    selected: HashSet<OsString>,
    /// The row the last click or key landed on, and where a range starts.
    cursor: Option<usize>,
    anchor: Option<usize>,
    typed: String,
    typed_at: Instant,
    /// A name to select once the folder has been read.
    select_after_load: Option<OsString>,

    /// The name of the file to save.
    name: Entity<InputState>,
    /// The text last put in `name` for a file that exists, and that file's own name: the
    /// text is a lossy copy of it, and is trimmed like a typed one.
    exact_name: Option<(String, OsString)>,
    location: Entity<InputState>,
    editing_location: bool,
    completions: Vec<Completion>,
    completion_ix: Option<usize>,
    _completing: Option<Task<()>>,
    /// The field for the name of a folder to create, while one is being created.
    new_folder: Option<Entity<InputState>>,

    choices: Vec<Choice>,
    menu: Option<Menu>,
    /// A menu that the click now being handled has just closed.
    menu_just_closed: Option<Menu>,
    read_only: bool,
    prompt: Option<Prompt>,
    error: Option<SharedString>,
    icons: HashMap<String, Option<PathBuf>>,
    /// Types whose icon is being looked up on a background thread.
    icons_pending: HashSet<String>,

    reply: Reply<Answer>,
    _subscriptions: Vec<Subscription>,
}

impl Chooser {
    pub fn new(
        setup: Setup,
        reply: Reply<Answer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Setup {
            spec,
            places,
            folder,
            home,
            db,
            app_id,
            recent_file,
            thumbnails: thumbnail_root,
        } = setup;
        let exact_name = spec
            .current_file
            .as_deref()
            .filter(|_| spec.current_name.is_none())
            .and_then(Path::file_name)
            .map(|name| (name.to_string_lossy().into_owned(), name.to_owned()));
        let initial_name = spec
            .current_name
            .clone()
            .or_else(|| exact_name.as_ref().map(|(shown, _)| shown.clone()))
            .unwrap_or_default();
        let name = input::new_state_with(&initial_name, cx);
        let location = input::new_state(cx);
        let subscriptions = vec![
            cx.subscribe(&name, |_, _, _: &TextChanged, cx| cx.notify()),
            cx.subscribe(&location, |this, _, _: &TextChanged, cx| {
                // What is typed replaces what was picked before it.
                if this.editing_location {
                    this.clear_selection();
                }
                this.refresh_completions(cx);
                cx.notify();
            }),
        ];
        let list_focus = cx.focus_handle().tab_stop(true);
        if matches!(spec.mode, Mode::Save) {
            input::focus(&name, window, cx);
        } else {
            window.focus(&list_focus, cx);
        }
        let mut this = Self {
            filter: spec.current_filter,
            choices: spec.choices.clone(),
            spec,
            focus: cx.focus_handle(),
            list_focus,
            scroll: UniformListScrollHandle::new(),
            db,
            home,
            places,
            app_id,
            recent_file,
            thumbnail_root,
            thumbnails: thumbnails::Cache::new(THUMBNAIL_MEMORY),
            dir: PathBuf::new(),
            recent: false,
            sort_before_recent: None,
            grid: false,
            columns: 1,
            entries: Vec::new(),
            rows: Vec::new(),
            loading: false,
            read_error: None,
            _reading: None,
            sort: SortKey::Name,
            ascending: true,
            show_hidden: false,
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            typed: String::new(),
            typed_at: Instant::now(),
            select_after_load: None,
            name,
            exact_name,
            location,
            editing_location: false,
            completions: Vec::new(),
            completion_ix: None,
            _completing: None,
            new_folder: None,
            menu: None,
            menu_just_closed: None,
            read_only: false,
            prompt: None,
            error: None,
            icons: HashMap::new(),
            icons_pending: HashSet::new(),
            reply,
            _subscriptions: subscriptions,
        };
        this.navigate(folder, cx);
        this
    }

    // The folder

    /// Opens `dir`: clears the list and reads the folder on a thread of its own.
    fn navigate(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        self.dir = dir.clone();
        // Meant for the folder being left.
        self.select_after_load = None;
        if self.recent {
            self.recent = false;
            if let Some((sort, ascending)) = self.sort_before_recent.take() {
                (self.sort, self.ascending) = (sort, ascending);
            }
        }
        self.clear_list();
        let want = self.want();
        let db = self.db.clone();
        self.read_from(move |tx| listing::read(dir, want, db, tx), cx);
    }

    /// Shows the recently used files, the latest first.
    fn show_recent(&mut self, cx: &mut Context<Self>) {
        if !self.recent {
            self.recent = true;
            self.sort_before_recent = Some((self.sort, self.ascending));
            (self.sort, self.ascending) = (SortKey::Modified, false);
        }
        self.clear_list();
        let (file, app_id, want) = (self.recent_file.clone(), self.app_id.clone(), self.want());
        let (db, home) = (self.db.clone(), self.home.clone());
        self.read_from(move |tx| recent::read(file, app_id, want, db, home, tx), cx);
    }

    fn want(&self) -> Want {
        Want {
            dirs_only: !self.spec.mode.lists_files(),
            sniff_content: self.spec.filters.iter().any(|f| f.wants_mime()),
        }
    }

    /// Forgets what the list held and what was being done to it.
    fn clear_list(&mut self) {
        self.entries.clear();
        self.rows.clear();
        self.clear_selection();
        self.read_error = None;
        self.error = None;
        self.prompt = None;
        self.loading = true;
        self.editing_location = false;
        self.completions.clear();
        self.new_folder = None;
    }

    /// Fills the list with what `read` sends, which runs on the background executor; dropping
    /// the task stops the reading.
    fn read_from(
        &mut self,
        read: impl FnOnce(UnboundedSender<Chunk>) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let (tx, mut chunks) = mpsc::unbounded();
        let reading = cx.background_executor().spawn(async move { read(tx) });
        self._reading = Some(cx.spawn(async move |this, cx| {
            let _reading = reading;
            while let Some(chunk) = chunks.next().await {
                if this.update(cx, |this, cx| this.receive(chunk, cx)).is_err() {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn receive(&mut self, chunk: Chunk, cx: &mut Context<Self>) {
        match chunk {
            Chunk::Entries(batch) => {
                self.entries.extend(batch);
                if self.entries.len() <= LIVE_SORT {
                    self.rebuild_rows();
                }
            }
            Chunk::Done => {
                self.loading = false;
                self.rebuild_rows();
                if let Some(name) = self.select_after_load.take()
                    && let Some(row) = self.row_of(&name)
                {
                    self.selected = HashSet::from([name]);
                    self.cursor = Some(row);
                    self.anchor = Some(row);
                    self.scroll_to(row, ScrollStrategy::Center);
                }
            }
            Chunk::Failed(reason) => {
                self.loading = false;
                self.select_after_load = None;
                self.read_error = Some(reason);
            }
        }
        cx.notify();
    }

    fn row_of(&self, name: &OsString) -> Option<usize> {
        self.rows
            .iter()
            .position(|&i| &self.entries[i].name == name)
    }

    fn entry(&self, row: usize) -> &Entry {
        &self.entries[self.rows[row]]
    }

    /// Chooses what is shown, and in which order, from what has been read.
    fn rebuild_rows(&mut self) {
        let db = &self.db;
        let filter = self.spec.filters.get(self.filter);
        let show_hidden = self.show_hidden;
        let mut rows: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                (show_hidden || !e.hidden)
                    && (e.is_dir || filter.is_none_or(|f| f.matches(db, &e.label, &e.mime)))
            })
            .map(|(i, _)| i)
            .collect();
        let (sort, ascending) = (self.sort, self.ascending);
        rows.sort_by(|&a, &b| {
            listing::compare(&self.entries[a], &self.entries[b], sort, ascending)
        });
        self.rows = rows;
        // Rows moved: find the cursor again by the name it was on.
        let first = self
            .rows
            .iter()
            .position(|&i| self.selected.contains(&self.entries[i].name));
        self.cursor = first;
        self.anchor = first;
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        if self.recent {
            return;
        }
        if let Some(parent) = self.dir.parent() {
            let came_from = self.dir.file_name().map(OsString::from);
            self.navigate(parent.to_path_buf(), cx);
            self.select_after_load = came_from;
        }
    }

    fn toggle_hidden(&mut self, cx: &mut Context<Self>) {
        self.show_hidden = !self.show_hidden;
        self.rebuild_rows();
        cx.notify();
    }

    fn sort_by(&mut self, key: SortKey, cx: &mut Context<Self>) {
        if self.sort == key {
            self.ascending = !self.ascending;
        } else {
            self.sort = key;
            self.ascending = true;
        }
        self.rebuild_rows();
        cx.notify();
    }

    fn set_filter(&mut self, index: usize, cx: &mut Context<Self>) {
        self.filter = index;
        self.rebuild_rows();
        cx.notify();
    }

    // Selection

    /// Whether the user can pick `entry`: `SaveFiles` only picks folders.
    fn enabled(&self, entry: &Entry) -> bool {
        entry.is_dir || self.spec.mode != Mode::SaveFiles
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
    }

    fn select_row(&mut self, row: usize) {
        self.selected = HashSet::from([self.entry(row).name.clone()]);
        self.cursor = Some(row);
        self.anchor = Some(row);
    }

    /// A click on `row`: it alone, or with Ctrl added to or removed from the selection, or
    /// with Shift everything from the last click up to it.
    fn click_row(
        &mut self,
        row: usize,
        modifiers: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.list_focus, cx);
        if !self.enabled(self.entry(row)) {
            return;
        }
        let multiple = self.spec.mode.multiple();
        if multiple && modifiers.shift {
            self.extend_to(row);
        } else if multiple && modifiers.control {
            let name = self.entry(row).name.clone();
            if !self.selected.remove(&name) {
                self.selected.insert(name);
            }
            self.cursor = Some(row);
            self.anchor = Some(row);
        } else {
            self.select_row(row);
        }
        self.after_selection_change(cx);
    }

    /// Selects every row from the anchor to `row`, folders only where files are not
    /// wanted and the other way round.
    fn extend_to(&mut self, row: usize) {
        let anchor = self.anchor.unwrap_or(row);
        let (from, to) = (anchor.min(row), anchor.max(row));
        self.selected = (from..=to)
            .map(|r| self.entry(r))
            .filter(|e| self.enabled(e) && self.wanted_kind(e))
            .map(|e| e.name.clone())
            .collect();
        self.cursor = Some(row);
    }

    /// Whether a bulk selection should take `entry`: files when opening files, folders when
    /// picking folders.
    fn wanted_kind(&self, entry: &Entry) -> bool {
        entry.is_dir == self.spec.mode.picks_folders() || self.spec.mode == Mode::Save
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        if !self.spec.mode.multiple() {
            return;
        }
        self.selected = (0..self.rows.len())
            .map(|r| self.entry(r))
            .filter(|e| self.wanted_kind(e))
            .map(|e| e.name.clone())
            .collect();
        self.after_selection_change(cx);
    }

    /// Moves the cursor by `delta` rows; with `extend` the range from the anchor follows.
    fn move_cursor(&mut self, delta: isize, extend: bool, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() as isize - 1;
        let row = match self.cursor {
            Some(c) => (c as isize + delta).clamp(0, last),
            None if delta >= 0 => 0,
            None => last,
        } as usize;
        self.go_to(row, extend, cx);
    }

    fn go_to(&mut self, row: usize, extend: bool, cx: &mut Context<Self>) {
        if extend && self.spec.mode.multiple() {
            self.extend_to(row);
        } else {
            self.select_row(row);
        }
        self.scroll_to(row, ScrollStrategy::Nearest);
        self.after_selection_change(cx);
    }

    /// Brings `row` into view: the grid scrolls by its lines.
    fn scroll_to(&self, row: usize, strategy: ScrollStrategy) {
        let line = if self.grid { row / self.columns } else { row };
        self.scroll.scroll_to_item(line, strategy);
    }

    /// How far Up and Down move: a line of the grid.
    fn line_step(&self) -> isize {
        if self.grid { self.columns as isize } else { 1 }
    }

    /// How far Page Up and Page Down move.
    fn page_step(&self) -> isize {
        if self.grid {
            self.columns as isize * GRID_PAGE
        } else {
            PAGE
        }
    }

    /// Left and Right move along a line of the grid, toward where the reading starts, and
    /// do nothing in a list.
    fn move_sideways(&mut self, toward_end: bool, extend: bool, cx: &mut Context<Self>) {
        if self.grid {
            let forward = toward_end != crate::i18n::rtl();
            self.move_cursor(if forward { 1 } else { -1 }, extend, cx);
        }
    }

    fn toggle_grid(&mut self, cx: &mut Context<Self>) {
        self.grid = !self.grid;
        if let Some(row) = self.cursor {
            self.scroll_to(row, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    /// Letters typed in the list jump to the next entry starting with them.
    fn type_ahead(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if text == "/" || text == "~" {
            self.start_location(Some(text), window, cx);
            return;
        }
        let now = Instant::now();
        if now.duration_since(self.typed_at) > TYPE_AHEAD {
            self.typed.clear();
        }
        self.typed_at = now;
        self.typed.push_str(&text.to_lowercase());
        let found = (0..self.rows.len())
            .find(|&r| self.entry(r).label.to_lowercase().starts_with(&self.typed));
        if let Some(row) = found {
            self.go_to(row, false, cx);
        }
    }

    /// The name field follows a file picked in the list when saving.
    fn after_selection_change(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        if self.spec.mode == Mode::Save && self.selected.len() == 1 {
            let picked = self
                .rows
                .iter()
                .map(|&i| &self.entries[i])
                .find(|e| self.selected.contains(&e.name) && !e.is_dir)
                .map(|e| (e.label.to_string(), e.name.clone()));
            if let Some((label, name)) = picked {
                input::set_text(&self.name, &label, cx);
                self.exact_name = Some((label, name));
            }
        }
        cx.notify();
    }

    // The location field

    /// Shows the location field, with `initial` typed in or else the current folder.
    fn start_location(
        &mut self,
        initial: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_location = true;
        let text = match initial {
            Some(text) => text.to_owned(),
            None => {
                let dir = self.dir.to_string_lossy();
                if dir.ends_with('/') {
                    dir.into_owned()
                } else {
                    format!("{dir}/")
                }
            }
        };
        input::set_text(&self.location, &text, cx);
        input::focus(&self.location, window, cx);
        cx.notify();
    }

    fn stop_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_location = false;
        self.completions.clear();
        self.completion_ix = None;
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    /// Looks up what could complete the typed path, off the UI thread.
    fn refresh_completions(&mut self, cx: &mut Context<Self>) {
        if !self.editing_location {
            return;
        }
        let typed = input::text(&self.location, cx);
        if typed.is_empty() {
            self.completions.clear();
            self.completion_ix = None;
            return;
        }
        let folder = paths::completion_folder(&self.dir, &typed, &self.home);
        let dirs_only = self.spec.mode.picks_folders();
        self._completing = Some(cx.spawn(async move |this, cx| {
            let names = cx
                .background_executor()
                .spawn(async move { folder_names(&folder) })
                .await;
            let _ = this.update(cx, |this, cx| {
                // The text may have moved on while the folder was read.
                if this.editing_location && input::text(&this.location, cx) == typed {
                    this.completions = paths::complete(&typed, &names, dirs_only);
                    this.completion_ix = None;
                    cx.notify();
                }
            });
        }));
    }

    fn apply_completion(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(completion) = self.completions.get(index) {
            let text = completion.text.clone();
            input::set_text(&self.location, &text, cx);
        }
    }

    /// Tab: the highlighted completion, else as much as all of them share.
    fn complete(&mut self, cx: &mut Context<Self>) {
        if let Some(i) = self.completion_ix {
            self.apply_completion(i, cx);
            return;
        }
        let texts: Vec<&str> = self.completions.iter().map(|c| c.text.as_str()).collect();
        let common = paths::common_prefix(&texts);
        if common.len() > input::text(&self.location, cx).len() {
            input::set_text(&self.location, &common, cx);
        }
    }

    fn step_completion(&mut self, delta: isize, cx: &mut Context<Self>) {
        let shown = self.completions.len().min(MAX_COMPLETIONS);
        if shown == 0 {
            return;
        }
        let next = match self.completion_ix {
            Some(i) => (i as isize + delta).rem_euclid(shown as isize) as usize,
            None if delta > 0 => 0,
            None => shown - 1,
        };
        self.completion_ix = Some(next);
        cx.notify();
    }

    // Accepting

    /// Whether the accept button can be pressed now.
    fn can_accept(&self, cx: &App) -> bool {
        match self.spec.mode {
            Mode::Open {
                directory: false, ..
            } => {
                if self.editing_location
                    && self.selected.is_empty()
                    && !input::text(&self.location, cx).trim().is_empty()
                {
                    return true;
                }
                self.selected_entries().next().is_some()
                    && self.selected_entries().all(|e| !e.is_dir)
            }
            Mode::Open {
                directory: true, ..
            }
            | Mode::SaveFiles => self.selected_entries().all(|e| e.is_dir),
            Mode::Save => !input::text(&self.name, cx).trim().is_empty(),
        }
    }

    fn selected_entries(&self) -> impl Iterator<Item = &Entry> {
        self.rows
            .iter()
            .map(|&i| &self.entries[i])
            .filter(|e| self.selected.contains(&e.name))
    }

    /// A double click: into a folder, or take the file.
    fn activate_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(&index) = self.rows.get(row) else {
            return;
        };
        let entry = &self.entries[index];
        if entry.is_dir {
            let dir = self.dir.join(&entry.name);
            self.navigate(dir, cx);
        } else if self.enabled(entry) {
            self.accept(window, cx);
        }
    }

    /// Enter: whatever the focused part of the dialog means by it.
    pub fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompt.is_some() {
            return self.answer_prompt(false, window, cx);
        }
        if let Some(field) = self.new_folder.clone()
            && input::focus_handle(&field, cx).is_focused(window)
        {
            return self.create_folder(cx);
        }
        if self.editing_location && input::focus_handle(&self.location, cx).is_focused(window) {
            if let Some(i) = self.completion_ix {
                return self.apply_completion(i, cx);
            }
            return self.submit_location(window, cx);
        }
        if input::focus_handle(&self.name, cx).is_focused(window) {
            return self.accept(window, cx);
        }
        // In the list, Enter on a folder goes into it, as a double click does.
        let sole = {
            let mut selected = self.selected_entries();
            match (selected.next(), selected.next()) {
                (Some(entry), None) => Some((entry.is_dir, self.dir.join(&entry.name))),
                _ => None,
            }
        };
        if let Some((true, dir)) = sole
            && matches!(
                self.spec.mode,
                Mode::Open {
                    directory: false,
                    ..
                } | Mode::Save
            )
        {
            return self.navigate(dir, cx);
        }
        self.accept(window, cx);
    }

    /// The accept button.
    pub fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_accept(cx) {
            return;
        }
        match self.spec.mode {
            Mode::Open {
                directory: false, ..
            } => {
                if self.editing_location && self.selected.is_empty() {
                    return self.submit_location(window, cx);
                }
                let picked: Vec<PathBuf> = self
                    .selected_entries()
                    .map(|e| self.dir.join(&e.name))
                    .collect();
                let Some(first) = picked.first() else {
                    return;
                };
                // The recent files are from many folders: the dialog ends in the first's.
                let folder = match first.parent() {
                    Some(parent) if self.recent => parent.to_path_buf(),
                    _ => self.dir.clone(),
                };
                self.finish(picked, folder, window);
            }
            Mode::Open {
                directory: true, ..
            } => {
                let mut picked: Vec<PathBuf> = self
                    .selected_entries()
                    .map(|e| self.dir.join(&e.name))
                    .collect();
                if picked.is_empty() {
                    picked.push(self.dir.clone());
                }
                self.finish(picked, self.dir.clone(), window);
            }
            Mode::Save => {
                let text = input::text(&self.name, cx);
                let path = match &self.exact_name {
                    Some((shown, name)) if *shown == text => self.dir.join(name),
                    _ => paths::resolve(&self.dir, text.trim(), &self.home),
                };
                self.save_to(path, window, cx);
            }
            Mode::SaveFiles => self.accept_folder(window, cx),
        }
    }

    /// `SaveFiles`: the chosen folder gets every requested file, after asking about the
    /// ones that are there already.
    fn accept_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self
            .selected_entries()
            .next()
            .map_or_else(|| self.dir.clone(), |e| self.dir.join(&e.name));
        if !listing::is_writable(&folder) {
            self.error = Some(t!("file_chooser.not_writable").into_owned().into());
            return cx.notify();
        }
        let mut existing: Vec<OsString> = Vec::new();
        for name in &self.spec.files {
            if folder.join(name).symlink_metadata().is_ok() && !existing.contains(name) {
                existing.push(name.clone());
            }
        }
        if existing.is_empty() {
            self.save_files(folder, false, window);
        } else {
            self.prompt = Some(Prompt::ReplaceMany { folder, existing });
            cx.notify();
        }
    }

    /// Finishes `SaveFiles` with one path per requested name. With `keep_existing`, a name
    /// that is taken gets a counter instead of replacing the file.
    fn save_files(&mut self, folder: PathBuf, keep_existing: bool, window: &mut Window) {
        let names = paths::assign_names(&self.spec.files, keep_existing, |n| {
            folder.join(n).symlink_metadata().is_ok()
        });
        let picked = names.iter().map(|n| folder.join(n)).collect();
        self.finish(picked, folder, window);
    }

    /// `SaveFile`: saves as `path`, after the checks a save needs.
    fn save_to(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if path.is_dir() {
            return self.navigate(path, cx);
        }
        let Some(folder) = path.parent().map(Path::to_path_buf) else {
            return;
        };
        if !folder.is_dir() {
            self.error = Some(t!("file_chooser.no_folder").into_owned().into());
            return cx.notify();
        }
        if !listing::is_writable(&folder) {
            self.error = Some(t!("file_chooser.not_writable").into_owned().into());
            return cx.notify();
        }
        if path.symlink_metadata().is_ok() {
            self.prompt = Some(Prompt::Replace(path));
            return cx.notify();
        }
        self.finish(vec![path], folder, window);
    }

    /// The answer to the overwrite question: replace, or (for several files) keep both.
    pub fn answer_prompt(&mut self, keep_both: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.prompt.take() {
            Some(Prompt::Replace(path)) => {
                let folder = path
                    .parent()
                    .map_or_else(|| self.dir.clone(), Path::to_path_buf);
                self.finish(vec![path], folder, window);
            }
            Some(Prompt::ReplaceMany { folder, .. }) => self.save_files(folder, keep_both, window),
            None => {}
        }
        cx.notify();
    }

    /// Sends the answer and closes the dialog.
    fn finish(&mut self, paths: Vec<PathBuf>, folder: PathBuf, window: &mut Window) {
        let answer = Answer {
            paths,
            folder,
            choices: self.choices.iter().map(Choice::answer).collect(),
            filter: (!self.spec.filters.is_empty()).then_some(self.filter),
            writable: matches!(self.spec.mode, Mode::Open { .. }).then_some(!self.read_only),
        };
        self.reply.send(answer, window);
    }

    /// Enter in the location field: go to the folder, or pick the file, it names.
    fn submit_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = input::text(&self.location, cx);
        if typed.trim().is_empty() {
            return;
        }
        let path = paths::resolve(&self.dir, &typed, &self.home);
        if path.is_dir() {
            return self.navigate(path, cx);
        }
        match self.spec.mode {
            Mode::Save => {
                if let Some(name) = path.file_name() {
                    input::set_text(&self.name, &name.to_string_lossy(), cx);
                }
                self.save_to(path, window, cx);
            }
            Mode::Open {
                directory: false, ..
            } if path.exists() => {
                let folder = path
                    .parent()
                    .map_or_else(|| self.dir.clone(), Path::to_path_buf);
                self.finish(vec![path], folder, window);
            }
            _ => {
                let name = path.to_string_lossy().into_owned();
                self.error = Some(
                    t!("file_chooser.not_found", name = name)
                        .into_owned()
                        .into(),
                );
                cx.notify();
            }
        }
    }

    // New folder

    fn toggle_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.recent {
            return;
        }
        if self.new_folder.take().is_some() {
            window.focus(&self.list_focus, cx);
        } else {
            let field = input::new_state(cx);
            self._subscriptions
                .push(cx.subscribe(&field, |_, _, _: &TextChanged, cx| cx.notify()));
            input::focus(&field, window, cx);
            self.new_folder = Some(field);
        }
        cx.notify();
    }

    fn create_folder(&mut self, cx: &mut Context<Self>) {
        let Some(field) = self.new_folder.clone() else {
            return;
        };
        let name = input::text(&field, cx).trim().to_owned();
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return;
        }
        match std::fs::create_dir(self.dir.join(&name)) {
            Ok(()) => {
                let dir = self.dir.clone();
                self.navigate(dir, cx);
                self.select_after_load = Some(OsString::from(name));
            }
            Err(e) => {
                let reason = listing::describe(&e);
                self.error = Some(
                    t!("file_chooser.create_failed", reason = reason)
                        .into_owned()
                        .into(),
                );
                cx.notify();
            }
        }
    }

    // Menus and choices

    fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        if self.menu_just_closed.take() == Some(menu) {
            return;
        }
        self.menu = if self.menu == Some(menu) {
            None
        } else {
            Some(menu)
        };
        cx.notify();
    }

    /// A click outside the open menu closes it; the button under the click must not
    /// reopen it, which `menu_just_closed` remembers until the click has been handled.
    fn close_menu(&mut self, cx: &mut Context<Self>) {
        self.menu_just_closed = self.menu.take();
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |this, _| this.menu_just_closed = None);
        })
        .detach();
        cx.notify();
    }

    fn pick(&mut self, menu: Menu, index: usize, cx: &mut Context<Self>) {
        match menu {
            Menu::Filter => self.set_filter(index, cx),
            Menu::Choice(c) => {
                if let Some(Choice {
                    kind: ChoiceKind::Combo { selected, .. },
                    ..
                }) = self.choices.get_mut(c)
                {
                    *selected = index;
                }
            }
        }
        self.menu = None;
        cx.notify();
    }

    fn toggle_choice(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(Choice {
            kind: ChoiceKind::Boolean(on),
            ..
        }) = self.choices.get_mut(index)
        {
            *on = !*on;
        }
        cx.notify();
    }

    /// Escape: closes the innermost thing that is open, and only then the dialog.
    pub fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            self.menu = None;
        } else if self.prompt.is_some() {
            self.prompt = None;
        } else if self.editing_location {
            return self.stop_location(window, cx);
        } else if self.new_folder.is_some() {
            return self.toggle_new_folder(window, cx);
        } else {
            return self.reply.cancel(window);
        }
        cx.notify();
    }

    // Thumbnails

    /// The preview of `entry` if it is in memory. Otherwise it is looked for, or made, on a
    /// thread of its own, and the list is drawn again when it is there.
    fn thumbnail(
        &mut self,
        entry: &Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        if entry.is_dir || entry.size == 0 {
            return None;
        }
        let key = (self.dir.join(&entry.name), entry.modified);
        match self.thumbnails.request(&key) {
            Request::Ready(image) => Some(image),
            Request::Wait => None,
            Request::Fetch => {
                let root = self.thumbnail_root.clone();
                let mime = entry.mime.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let (path, mtime) = key.clone();
                    let png = cx
                        .background_executor()
                        .spawn(async move { thumbnails::fetch(&root, &path, mtime, &mime) })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        let loaded = png.and_then(|bytes| {
                            let image = gpui::Image::from_bytes(gpui::ImageFormat::PNG, bytes)
                                .to_image_data(cx.svg_renderer())
                                .ok()?;
                            let size = image.size(0);
                            let weight = size.width.0 as usize * size.height.0 as usize * 4;
                            Some((image, weight))
                        });
                        for dropped in this.thumbnails.finish(key, loaded) {
                            let _ = window.drop_image(dropped);
                        }
                        cx.notify();
                    });
                })
                .detach();
                None
            }
        }
    }

    // Icons

    /// The theme's icon for a type of file. Reading the theme takes many syscalls, so a type
    /// not seen yet is looked up on a thread of its own and the list is drawn again when found.
    fn icon_for(
        &mut self,
        mime: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        if let Some(found) = self.icons.get(mime) {
            return found.clone();
        }
        if self.icons_pending.insert(mime.to_owned()) {
            let mime = mime.to_owned();
            cx.spawn_in(window, async move |this, cx| {
                let key = mime.clone();
                let found = cx
                    .background_executor()
                    .spawn(async move {
                        let dashed = mime.replace('/', "-");
                        let group = mime.split('/').next().unwrap_or_default();
                        let candidates = if mime == super::mime::DIRECTORY {
                            vec!["inode-directory".to_owned(), "folder".to_owned()]
                        } else {
                            vec![
                                dashed,
                                format!("{group}-x-generic"),
                                "text-x-generic".to_owned(),
                            ]
                        };
                        candidates
                            .iter()
                            .find_map(|name| crate::desktop::icon_path(name, 24))
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.icons_pending.remove(&key);
                    this.icons.insert(key, found);
                    cx.notify();
                });
            })
            .detach();
        }
        None
    }
}

/// The entries of `folder` as `(name, is_folder)`, for completion; at most 20 000 of them.
fn folder_names(folder: &Path) -> Vec<(String, bool)> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .take(20_000)
        .map(|e| {
            let is_dir = std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir());
            (
                String::from_utf8_lossy(e.file_name().as_bytes()).into_owned(),
                is_dir,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dialog, portals::file_chooser::options::Dict};
    use futures::channel::oneshot;
    use gpui::{TestAppContext, VisualTestContext};
    use std::ffi::OsStr;

    /// A folder with two files, a folder and a hidden file, deleted when dropped.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("file-chooser-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(path.join("sub")).unwrap();
            for file in ["b.png", "a.txt", ".hidden"] {
                std::fs::write(path.join(file), "x").unwrap();
            }
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(
        mode: Mode,
        folder: &Folder,
        edit: impl FnOnce(&mut Spec),
        cx: &mut TestAppContext,
    ) -> (
        Entity<Chooser>,
        oneshot::Receiver<Answer>,
        VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            dialog::bind_keys(cx);
            bind_keys(cx);
        });
        let mut spec = Spec::from_options(mode, "Test".into(), &Dict::new());
        edit(&mut spec);
        let setup = Setup {
            spec,
            places: Vec::new(),
            folder: folder.0.clone(),
            home: folder.0.clone(),
            db: Arc::new(MimeDb::parse("*.txt:text/plain\n*.png:image/png", "", "")),
            app_id: "org.example.App".into(),
            recent_file: folder.0.join("recently-used.xbel"),
            thumbnails: folder.0.join("thumbnails"),
        };
        let (reply, answer) = Reply::detached();
        let (chooser, cx) = cx.add_window_view(|window, cx| Chooser::new(setup, reply, window, cx));
        // The folder is read on the background executor, which the test drives.
        cx.run_until_parked();
        (chooser, answer, cx)
    }

    fn labels(chooser: &Entity<Chooser>, cx: &VisualTestContext) -> Vec<String> {
        chooser.read_with(cx, |c, _| {
            (0..c.rows.len())
                .map(|r| c.entry(r).label.to_string())
                .collect()
        })
    }

    #[gpui::test]
    fn folders_come_first_and_hidden_files_wait_for_the_switch(cx: &mut TestAppContext) {
        let folder = Folder::new("list");
        let (chooser, _answer, mut cx) = open(
            Mode::Open {
                multiple: false,
                directory: false,
            },
            &folder,
            |_| {},
            cx,
        );
        let cx = &mut cx;
        assert_eq!(labels(&chooser, cx), ["sub", "a.txt", "b.png"]);
        cx.simulate_keystrokes("ctrl-h");
        assert_eq!(labels(&chooser, cx), ["sub", ".hidden", "a.txt", "b.png"]);
    }

    #[gpui::test]
    fn keys_pick_a_file_and_enter_answers(cx: &mut TestAppContext) {
        let folder = Folder::new("pick");
        let (_, mut answer, mut cx) = open(
            Mode::Open {
                multiple: true,
                directory: false,
            },
            &folder,
            |_| {},
            cx,
        );
        let cx = &mut cx;
        // Down twice: the folder, then a.txt; shift-down adds b.png.
        cx.simulate_keystrokes("down down shift-down enter");
        let answer = answer.try_recv().unwrap().expect("answered");
        assert_eq!(
            answer.paths,
            [folder.0.join("a.txt"), folder.0.join("b.png")]
        );
        assert_eq!(answer.writable, Some(true));
    }

    #[gpui::test]
    fn typing_jumps_to_a_name_and_enter_on_a_folder_goes_in(cx: &mut TestAppContext) {
        let folder = Folder::new("ahead");
        let (chooser, mut answer, mut cx) = open(
            Mode::Open {
                multiple: false,
                directory: false,
            },
            &folder,
            |_| {},
            cx,
        );
        let cx = &mut cx;
        cx.simulate_input("su");
        cx.simulate_keystrokes("enter");
        assert_eq!(
            chooser.read_with(cx, |c, _| c.dir.clone()),
            folder.0.join("sub")
        );
        assert!(answer.try_recv().unwrap().is_none());
    }

    #[gpui::test]
    fn a_filter_hides_other_files(cx: &mut TestAppContext) {
        let folder = Folder::new("filter");
        let (chooser, _answer, mut cx) = open(
            Mode::Open {
                multiple: false,
                directory: false,
            },
            &folder,
            |spec| {
                spec.filters = vec![super::super::filter::Filter::from_wire((
                    "Images".into(),
                    vec![(0, "*.png".into())],
                ))];
            },
            cx,
        );
        let cx = &mut cx;
        assert_eq!(labels(&chooser, cx), ["sub", "b.png"]);
    }

    #[gpui::test]
    fn saving_over_a_file_asks_first(cx: &mut TestAppContext) {
        let folder = Folder::new("save");
        let (chooser, mut answer, mut cx) = open(
            Mode::Save,
            &folder,
            |spec| spec.current_name = Some("a.txt".into()),
            cx,
        );
        let cx = &mut cx;
        cx.simulate_keystrokes("enter");
        assert!(chooser.read_with(cx, |c, _| c.prompt.is_some()));
        assert!(answer.try_recv().unwrap().is_none());
        cx.simulate_keystrokes("enter");
        let answer = answer.try_recv().unwrap().expect("answered");
        assert_eq!(answer.paths, [folder.0.join("a.txt")]);
    }

    #[gpui::test]
    fn the_location_field_and_the_selection_do_not_answer_for_each_other(cx: &mut TestAppContext) {
        let folder = Folder::new("location");
        let (chooser, mut answer, mut cx) = open(
            Mode::Open {
                multiple: false,
                directory: false,
            },
            &folder,
            |_| {},
            cx,
        );
        let cx = &mut cx;
        // a.txt is picked, then another path is typed.
        cx.simulate_keystrokes("down down ctrl-l");
        assert!(chooser.read_with(cx, |c, _| c.selected.is_empty()));
        // A folder clicked while the field shows is no file to open.
        chooser.update_in(cx, |c, window, cx| {
            c.click_row(0, Modifiers::default(), window, cx);
            c.accept(window, cx);
        });
        assert!(answer.try_recv().unwrap().is_none());
        cx.simulate_keystrokes("ctrl-l");
        cx.simulate_input("b.png");
        chooser.update_in(cx, |c, window, cx| c.accept(window, cx));
        let answer = answer.try_recv().unwrap().expect("answered");
        assert_eq!(answer.paths, [folder.0.join("b.png")]);
    }

    #[gpui::test]
    fn saving_over_a_picked_file_keeps_its_name_byte_for_byte(cx: &mut TestAppContext) {
        let folder = Folder::new("bytes");
        // Not UTF-8, and with the spaces a typed name would lose.
        let name = OsStr::from_bytes(b" caf\xe9.txt ");
        std::fs::write(folder.0.join(name), "x").unwrap();
        let (chooser, mut answer, mut cx) = open(Mode::Save, &folder, |_| {}, cx);
        let cx = &mut cx;
        chooser.update(cx, |c, cx| {
            let row = c.row_of(&name.to_owned()).expect("listed");
            c.select_row(row);
            c.after_selection_change(cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        assert!(chooser.read_with(cx, |c, _| c.prompt.is_some()));
        cx.simulate_keystrokes("enter");
        let answer = answer.try_recv().unwrap().expect("answered");
        assert_eq!(answer.paths, [folder.0.join(name)]);
    }

    #[gpui::test]
    fn escape_closes_the_location_field_before_the_dialog(cx: &mut TestAppContext) {
        let folder = Folder::new("escape");
        let (chooser, mut answer, mut cx) = open(
            Mode::Open {
                multiple: false,
                directory: false,
            },
            &folder,
            |_| {},
            cx,
        );
        let cx = &mut cx;
        cx.simulate_keystrokes("ctrl-l");
        assert!(chooser.read_with(cx, |c, _| c.editing_location));
        cx.simulate_keystrokes("escape");
        assert!(!chooser.read_with(cx, |c, _| c.editing_location));
        assert!(answer.try_recv().unwrap().is_none());
    }

    #[gpui::test]
    fn save_files_keeps_both_when_names_are_taken(cx: &mut TestAppContext) {
        let folder = Folder::new("many");
        let (chooser, mut answer, mut cx) = open(
            Mode::SaveFiles,
            &folder,
            |spec| spec.files = vec!["a.txt".into(), "new.txt".into()],
            cx,
        );
        let cx = &mut cx;
        cx.simulate_keystrokes("enter");
        let prompt_shown = chooser.read_with(cx, |c, _| {
            matches!(c.prompt, Some(Prompt::ReplaceMany { .. }))
        });
        assert!(prompt_shown);
        chooser.update_in(cx, |c, window, cx| c.answer_prompt(true, window, cx));
        let answer = answer.try_recv().unwrap().expect("answered");
        assert_eq!(
            answer.paths,
            [folder.0.join("a (1).txt"), folder.0.join("new.txt")]
        );
    }
    #[gpui::test]
    fn the_recent_place_lists_recent_files_through_the_filter_and_answers_with_their_folder(
        cx: &mut TestAppContext,
    ) {
        let folder = Folder::new("recent");
        let elsewhere = Folder::new("recent-elsewhere");
        let xbel = |path: &Path| {
            format!(
                "<bookmark href=\"{}\" added=\"2026-01-01T00:00:00Z\" modified=\"2026-01-01T00:00:00Z\" visited=\"2026-01-01T00:00:00Z\"/>",
                paths::uri(path)
            )
        };
        std::fs::write(
            folder.0.join("recently-used.xbel"),
            format!(
                "<xbel version=\"1.0\">{}{}{}</xbel>",
                xbel(&elsewhere.0.join("a.txt")),
                xbel(&elsewhere.0.join("b.png")),
                xbel(&elsewhere.0.join("missing.txt")),
            ),
        )
        .unwrap();
        let (chooser, mut answer, mut cx) = open(
            Mode::Open {
                multiple: false,
                directory: false,
            },
            &folder,
            |spec| {
                spec.filters = vec![super::super::filter::Filter::from_wire((
                    "Text".into(),
                    vec![(0, "*.txt".into())],
                ))];
            },
            cx,
        );
        let cx = &mut cx;
        chooser.update(cx, |c, cx| c.show_recent(cx));
        cx.run_until_parked();
        // Only what exists, and what the filter lets through.
        assert_eq!(labels(&chooser, cx), ["a.txt"]);
        cx.simulate_keystrokes("down enter");
        let answer = answer.try_recv().unwrap().expect("answered");
        assert_eq!(answer.paths, [elsewhere.0.join("a.txt")]);
        assert_eq!(answer.folder, elsewhere.0);
    }

    #[gpui::test]
    fn left_and_right_move_through_the_grid_and_do_nothing_in_a_list(cx: &mut TestAppContext) {
        let folder = Folder::new("grid");
        let (chooser, _answer, mut cx) = open(
            Mode::Open {
                multiple: false,
                directory: false,
            },
            &folder,
            |_| {},
            cx,
        );
        let cx = &mut cx;
        let selected = |cx: &VisualTestContext| {
            chooser.read_with(cx, |c, _| {
                let mut names: Vec<String> = c
                    .selected
                    .iter()
                    .map(|n| n.to_string_lossy().into_owned())
                    .collect();
                names.sort();
                names
            })
        };
        cx.simulate_keystrokes("right right");
        assert!(selected(cx).is_empty());
        chooser.update(cx, |c, cx| c.toggle_grid(cx));
        cx.run_until_parked();
        assert!(chooser.read_with(cx, |c, _| c.columns) >= 1);
        // The first key lands on the first entry, the next one moves along the line.
        cx.simulate_keystrokes("right right");
        assert_eq!(selected(cx), ["a.txt"]);
    }
}
