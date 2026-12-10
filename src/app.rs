//! The egui user interface.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use egui::{CentralPanel, ComboBox, Context, Panel, RichText, ScrollArea, Ui};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

use crate::config::Config;
use crate::library::{
    AUDIO_STEM, Library, NoteMeta, SUMMARY_FILE, TRANSCRIPT_FILE, display_folder, parse_folder,
    write_meta_if_missing,
};
use crate::plaud::{Backend, ContentKind, FileDetails, FileEntry, PAGE_SIZE, Result};

type Job = Box<dyn FnOnce() + Send>;

/// Where backend calls run.
pub enum Executor {
    /// On the calling thread, during the frame. Deterministic: used by tests.
    Inline,
    /// On a pool of worker threads.
    Pool(Sender<Job>),
}

impl Executor {
    pub fn pool(workers: usize) -> Self {
        let (tx, rx) = channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        for _ in 0..workers.max(1) {
            let rx = Arc::clone(&rx);
            std::thread::spawn(move || {
                loop {
                    let job = rx.lock().expect("job queue poisoned").recv();
                    match job {
                        Ok(job) => job(),
                        Err(_) => break,
                    }
                }
            });
        }
        Self::Pool(tx)
    }

    fn spawn(&self, job: Job) {
        match self {
            Self::Inline => job(),
            Self::Pool(tx) => {
                let _ = tx.send(job);
            }
        }
    }
}

/// The state of something fetched in the background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Loadable<T> {
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> From<Result<T>> for Loadable<T> {
    fn from(result: Result<T>) -> Self {
        match result {
            Ok(v) => Self::Ready(v),
            Err(e) => Self::Failed(e),
        }
    }
}

/// A recording in the list.
pub struct FileRow {
    pub entry: FileEntry,
    pub details: Loadable<FileDetails>,
}

impl FileRow {
    pub fn details(&self) -> Option<&FileDetails> {
        match &self.details {
            Loadable::Ready(d) => Some(d),
            _ => None,
        }
    }

    pub fn name(&self) -> &str {
        self.details().map_or(&self.entry.name, |d| &d.name)
    }

    /// Sort key: the start time when known, else the listing date.
    fn when(&self) -> &str {
        self.details()
            .map(|d| d.start_at.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.entry.date)
    }
}

/// Which recordings the list shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    /// Recordings without a note in the library.
    NotSaved,
    /// Recordings whose note is in this folder or below it.
    Folder(PathBuf),
}

/// The text shown in the right pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Summary,
    Transcript,
}

enum Msg {
    Page {
        generation: u64,
        page: u32,
        result: Result<Vec<FileEntry>>,
    },
    Details {
        generation: u64,
        id: String,
        result: Result<FileDetails>,
    },
    Content {
        id: String,
        kind: ContentKind,
        result: Result<String>,
    },
    Downloaded {
        id: String,
        kind: ContentKind,
        /// The library root and the note folder (relative to it) the download went to.
        root: PathBuf,
        dir: PathBuf,
        result: Result<PathBuf>,
    },
}

pub struct PlinxApp {
    backend: Arc<dyn Backend>,
    /// Listing and details.
    background: Executor,
    /// What the user asked for: content to view and downloads.
    foreground: Executor,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,

    started: bool,
    /// Bumped by each refresh, so answers to an older listing are dropped.
    generation: u64,
    listing: Loadable<()>,
    files: Vec<FileRow>,
    /// Recordings ticked for download.
    checked: BTreeSet<String>,
    /// Recording shown in the right pane.
    current: Option<String>,
    tab: Tab,
    contents: HashMap<(String, ContentKind), Loadable<String>>,
    downloads: HashMap<(String, ContentKind), Loadable<PathBuf>>,
    md_cache: CommonMarkCache,

    /// Where settings are saved; `None` keeps them in memory only.
    config_path: Option<PathBuf>,
    library: Library,
    /// Subfolder (relative to the root) where new notes are saved.
    target_folder: PathBuf,
    filter: Filter,
    root_input: String,
    new_folder_input: String,
    /// The outcome of the last folder operation.
    notice: Option<Result<String>>,
}

impl PlinxApp {
    /// An app that runs backend calls on worker threads, with the user's saved settings.
    pub fn new(backend: impl Backend) -> Self {
        let app = Self::with_executors(backend, Executor::pool(4), Executor::pool(3));
        match Config::default_path() {
            Some(path) => app.with_config_file(path),
            None => app,
        }
    }

    /// An app that runs backend calls inline, during the frame (for tests).
    pub fn new_inline(backend: impl Backend) -> Self {
        Self::with_executors(backend, Executor::Inline, Executor::Inline)
    }

    /// Loads settings from `path`, and saves them there when they change.
    pub fn with_config_file(mut self, path: PathBuf) -> Self {
        let config = Config::load(&path);
        self.config_path = Some(path);
        self.apply_config(config);
        self
    }

    /// Uses `root` as the notes root, without saving it.
    pub fn with_notes_root(mut self, root: impl Into<PathBuf>) -> Self {
        let config = Config {
            notes_root: root.into(),
            target_folder: PathBuf::new(),
        };
        self.apply_config(config);
        self
    }

    fn apply_config(&mut self, config: Config) {
        self.root_input = config.notes_root.display().to_string();
        self.library = Library::scan(config.notes_root);
        self.target_folder = config.target_folder;
    }

    pub fn with_executors(
        backend: impl Backend,
        background: Executor,
        foreground: Executor,
    ) -> Self {
        let (tx, rx) = channel();
        Self {
            backend: Arc::new(backend),
            background,
            foreground,
            tx,
            rx,
            started: false,
            generation: 0,
            listing: Loadable::Loading,
            files: Vec::new(),
            checked: BTreeSet::new(),
            current: None,
            tab: Tab::Summary,
            contents: HashMap::new(),
            downloads: HashMap::new(),
            md_cache: CommonMarkCache::default(),
            config_path: None,
            library: Library::default(),
            target_folder: PathBuf::new(),
            filter: Filter::All,
            root_input: String::new(),
            new_folder_input: String::new(),
            notice: None,
        }
        .with_notes_root(Config::default().notes_root)
    }

    pub fn files(&self) -> &[FileRow] {
        &self.files
    }

    pub fn download_state(&self, id: &str, kind: ContentKind) -> Option<&Loadable<PathBuf>> {
        self.downloads.get(&(id.to_owned(), kind))
    }

    pub fn library(&self) -> &Library {
        &self.library
    }

    pub fn target_folder(&self) -> &Path {
        &self.target_folder
    }

    /// Switches to another notes root, reads it and saves the setting.
    pub fn set_notes_root(&mut self, root: impl Into<PathBuf>) {
        let root = root.into();
        self.root_input = root.display().to_string();
        self.library = Library::scan(root);
        if !self.library.folders().contains(&self.target_folder) {
            self.target_folder = PathBuf::new();
        }
        if let Filter::Folder(_) = self.filter {
            self.filter = Filter::All;
        }
        self.save_config();
    }

    /// Sets the subfolder where new notes go, and saves the setting.
    pub fn set_target_folder(&mut self, folder: impl Into<PathBuf>) {
        self.target_folder = folder.into();
        self.save_config();
    }

    fn save_config(&mut self) {
        let Some(path) = &self.config_path else {
            return;
        };
        let config = Config {
            notes_root: self.library.root().to_owned(),
            target_folder: self.target_folder.clone(),
        };
        if let Err(e) = config.save(path) {
            self.notice = Some(Err(e));
        }
    }

    /// Creates a subfolder from what the user typed, and makes it the target folder.
    pub fn create_folder(&mut self, input: &str) {
        let result = parse_folder(input).and_then(|rel| {
            if rel.as_os_str().is_empty() {
                return Err("type a folder name first".to_owned());
            }
            self.library.create_folder(&rel)?;
            Ok(rel)
        });
        match result {
            Ok(rel) => {
                self.notice = Some(Ok(format!("Created {}", display_folder(&rel))));
                self.new_folder_input.clear();
                self.set_target_folder(rel);
            }
            Err(e) => self.notice = Some(Err(e)),
        }
    }

    /// Moves the saved note of each recording in `ids` into the target folder.
    pub fn move_to_target(&mut self, ids: &[String]) {
        let to = self.target_folder.clone();
        let (mut moved, mut errors) = (0, Vec::new());
        for id in ids {
            if self.library.note(id).is_none() {
                continue;
            }
            let busy = ContentKind::ALL
                .iter()
                .any(|&k| self.downloads.get(&(id.clone(), k)) == Some(&Loadable::Loading));
            if busy {
                errors.push("a download is still running".to_owned());
                continue;
            }
            match self.library.move_note(id, &to) {
                Ok(_) => moved += 1,
                Err(e) => errors.push(e),
            }
        }
        self.notice = Some(match errors.first() {
            None if moved == 0 => Err("nothing to move: no saved notes selected".to_owned()),
            None => Ok(format!("Moved {moved} note(s) to {}", display_folder(&to))),
            Some(e) => Err(format!("Moved {moved}, {} failed: {e}", errors.len())),
        });
    }

    fn spawn(
        &self,
        ctx: &Context,
        foreground: bool,
        work: impl FnOnce(&dyn Backend) -> Msg + Send + 'static,
    ) {
        let backend = Arc::clone(&self.backend);
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let executor = if foreground {
            &self.foreground
        } else {
            &self.background
        };
        executor.spawn(Box::new(move || {
            let _ = tx.send(work(&*backend));
            ctx.request_repaint();
        }));
    }

    fn refresh(&mut self, ctx: &Context) {
        self.started = true;
        self.generation += 1;
        self.listing = Loadable::Loading;
        self.files.clear();
        self.request_page(ctx, 1);
    }

    fn request_page(&self, ctx: &Context, page: u32) {
        let generation = self.generation;
        self.spawn(ctx, false, move |b| Msg::Page {
            generation,
            page,
            result: b.list_page(page, PAGE_SIZE),
        });
    }

    fn request_content(&mut self, ctx: &Context, id: &str, kind: ContentKind) {
        let key = (id.to_owned(), kind);
        if self.contents.contains_key(&key) {
            return;
        }
        self.contents.insert(key, Loadable::Loading);
        let id = id.to_owned();
        self.spawn(ctx, true, move |b| {
            let result = match kind {
                ContentKind::Summary => b.summary(&id),
                ContentKind::Transcript => b.transcript(&id),
                ContentKind::Audio => Err("audio cannot be displayed".to_owned()),
            };
            Msg::Content { id, kind, result }
        });
    }

    /// Downloads one piece of content of one recording into its note: the existing one,
    /// or a new one in the target folder.
    pub fn start_download(&mut self, ctx: &Context, id: &str, kind: ContentKind) {
        let key = (id.to_owned(), kind);
        if self.downloads.get(&key) == Some(&Loadable::Loading) {
            return;
        }
        let row = self.files.iter().find(|r| r.entry.id == id);
        if let Some(details) = row.and_then(FileRow::details)
            && !kind.available_in(details)
        {
            self.downloads.insert(
                key,
                Loadable::Failed(format!("no {kind} for this recording")),
            );
            return;
        }
        let name = row.map_or(id, FileRow::name);
        let dir = self.library.note_dir_for(id, name, &self.target_folder);
        let root = self.library.root().to_owned();
        let details = row.and_then(FileRow::details);
        let meta = NoteMeta {
            id: id.to_owned(),
            name: name.to_owned(),
            created_at: details.map(|d| d.created_at.clone()).unwrap_or_default(),
            start_at: details.map(|d| d.start_at.clone()).unwrap_or_default(),
            duration: details.map(|d| d.duration.clone()).unwrap_or_default(),
        };
        let cached = match self.contents.get(&key) {
            Some(Loadable::Ready(text)) => Some(text.clone()),
            _ => None,
        };
        self.downloads.insert(key, Loadable::Loading);
        let id = id.to_owned();
        self.spawn(ctx, true, move |b| {
            let result = download(b, kind, &root.join(&dir), &meta, cached);
            Msg::Downloaded {
                id,
                kind,
                root,
                dir,
                result,
            }
        });
    }

    fn poll(&mut self, ctx: &Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Page {
                    generation,
                    page,
                    result,
                } if generation == self.generation => match result {
                    Ok(entries) => {
                        let full_page = entries.len() >= PAGE_SIZE as usize;
                        for entry in entries {
                            if self.files.iter().any(|r| r.entry.id == entry.id) {
                                continue;
                            }
                            let id = entry.id.clone();
                            self.files.push(FileRow {
                                entry,
                                details: Loadable::Loading,
                            });
                            self.spawn(ctx, false, move |b| Msg::Details {
                                generation,
                                result: b.details(&id),
                                id,
                            });
                        }
                        self.sort();
                        if full_page {
                            self.request_page(ctx, page + 1);
                        } else {
                            self.listing = Loadable::Ready(());
                        }
                    }
                    Err(e) => self.listing = Loadable::Failed(e),
                },
                Msg::Details {
                    generation,
                    id,
                    result,
                } if generation == self.generation => {
                    if let Some(row) = self.files.iter_mut().find(|r| r.entry.id == id) {
                        row.details = result.into();
                        self.sort();
                    }
                }
                Msg::Page { .. } | Msg::Details { .. } => {} // from an older listing
                Msg::Content { id, kind, result } => {
                    self.contents.insert((id, kind), result.into());
                }
                Msg::Downloaded {
                    id,
                    kind,
                    root,
                    dir,
                    result,
                } => {
                    if result.is_ok() && root == self.library.root() {
                        self.library.record_saved(&id, &dir, kind);
                    }
                    self.downloads.insert((id, kind), result.into());
                }
            }
        }
    }

    /// Most recent first.
    fn sort(&mut self) {
        self.files.sort_by(|a, b| {
            b.when()
                .cmp(a.when())
                .then_with(|| b.entry.id.cmp(&a.entry.id))
        });
    }

    /// Draws the whole application into `ui`.
    pub fn ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        if !self.started {
            self.refresh(&ctx);
        }

        Panel::top("top").show(ui, |ui| self.top_bar(ui));
        Panel::bottom("actions").show(ui, |ui| self.actions_bar(ui));
        Panel::left("files")
            .default_size(480.0)
            .min_size(280.0)
            .show(ui, |ui| self.file_list(ui));
        CentralPanel::default().show(ui, |ui| self.detail_view(ui));
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("Plinx");
            ui.label("Plaud recordings");
            ui.separator();
            if ui.button("Refresh").clicked() {
                let ctx = ui.ctx().clone();
                self.refresh(&ctx);
            }
            let pending = self
                .files
                .iter()
                .filter(|r| r.details == Loadable::Loading)
                .count();
            match &self.listing {
                Loadable::Loading => {
                    ui.spinner();
                    ui.label(format!("Listing recordings… {} so far", self.files.len()));
                }
                Loadable::Failed(e) => {
                    ui.colored_label(ui.visuals().error_fg_color, format!("Listing failed: {e}"));
                }
                Loadable::Ready(()) if pending > 0 => {
                    ui.spinner();
                    ui.label(format!(
                        "{} recordings, fetching details ({pending} left)",
                        self.files.len()
                    ));
                }
                Loadable::Ready(()) => {
                    ui.label(format!("{} recordings", self.files.len()));
                }
            }
        });
        ui.add_space(2.0);
    }

    fn actions_bar(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let label = ui.label("Notes root:");
            let edit = ui
                .add(egui::TextEdit::singleline(&mut self.root_input).desired_width(420.0))
                .labelled_by(label.id);
            let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Use this root").clicked() || entered {
                let root = expand_home(self.root_input.trim());
                self.set_notes_root(root);
            }
            if ui.button("Rescan").clicked() {
                self.set_notes_root(self.library.root().to_owned());
            }
        });
        ui.horizontal(|ui| {
            let label = ui.label("Save new notes in:");
            let mut target = self.target_folder.clone();
            let combo = ComboBox::from_id_salt("target_folder")
                .selected_text(display_folder(&target))
                .show_ui(ui, |ui| {
                    for folder in self.library.folders() {
                        let text = format!(
                            "{} ({})",
                            display_folder(folder),
                            self.library.count_in(folder)
                        );
                        ui.selectable_value(&mut target, folder.clone(), text);
                    }
                });
            combo.response.labelled_by(label.id);
            if target != self.target_folder {
                self.set_target_folder(target);
            }
            ui.separator();
            let label = ui.label("New subfolder:");
            let edit = ui
                .add(
                    egui::TextEdit::singleline(&mut self.new_folder_input)
                        .hint_text("Projects/Tweezer")
                        .desired_width(200.0),
                )
                .labelled_by(label.id);
            let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Create").clicked() || entered {
                let input = std::mem::take(&mut self.new_folder_input);
                self.create_folder(&input);
            }
            match &self.notice {
                None => {}
                Some(Ok(text)) => {
                    ui.label(text);
                }
                Some(Err(e)) => {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
            }
        });
        ui.horizontal(|ui| {
            let n = self.checked.len();
            ui.label(format!("{n} selected, download:"));
            let mut requested: Vec<ContentKind> = Vec::new();
            ui.add_enabled_ui(n > 0, |ui| {
                for (kind, label) in [
                    (ContentKind::Audio, "Audio files"),
                    (ContentKind::Summary, "Summaries"),
                    (ContentKind::Transcript, "Transcripts"),
                ] {
                    if ui.button(label).clicked() {
                        requested.push(kind);
                    }
                }
                if ui.button("All 3").clicked() {
                    requested.extend(ContentKind::ALL);
                }
                ui.separator();
                let move_label = format!("Move to {}", display_folder(&self.target_folder));
                if ui.button(move_label).clicked() {
                    let ids: Vec<String> = self.checked.iter().cloned().collect();
                    self.move_to_target(&ids);
                }
            });
            if !requested.is_empty() {
                let ctx = ui.ctx().clone();
                let ids: Vec<String> = self.checked.iter().cloned().collect();
                for id in &ids {
                    for &kind in &requested {
                        self.start_download(&ctx, id, kind);
                    }
                }
            }
            self.download_status(ui);
        });
        ui.add_space(4.0);
    }

    fn download_status(&self, ui: &mut Ui) {
        let count = |pred: fn(&Loadable<PathBuf>) -> bool| {
            self.downloads.values().filter(|l| pred(l)).count()
        };
        let running = count(|l| matches!(l, Loadable::Loading));
        let done = count(|l| matches!(l, Loadable::Ready(_)));
        let failed = count(|l| matches!(l, Loadable::Failed(_)));
        if running + done + failed == 0 {
            return;
        }
        ui.separator();
        if running > 0 {
            ui.spinner();
            ui.label(format!("{running} downloading"));
        }
        if done > 0 {
            ui.label(format!("{done} saved"));
        }
        if failed > 0 {
            ui.colored_label(ui.visuals().error_fg_color, format!("{failed} failed"));
        }
    }

    fn file_list(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        let visible: Vec<String> = self
            .files
            .iter()
            .filter(|r| shown(&self.filter, &self.library, r))
            .map(|r| r.entry.id.clone())
            .collect();
        ui.horizontal(|ui| {
            let all = !visible.is_empty() && visible.iter().all(|id| self.checked.contains(id));
            let mut toggle = all;
            if ui.checkbox(&mut toggle, "Select all").changed() {
                if toggle {
                    self.checked.extend(visible.iter().cloned());
                } else {
                    for id in &visible {
                        self.checked.remove(id);
                    }
                }
            }
            ui.separator();
            let label = ui.label("Show:");
            let filter_text = |f: &Filter| match f {
                Filter::All => "All recordings".to_owned(),
                Filter::NotSaved => "Not saved".to_owned(),
                Filter::Folder(folder) => format!("Saved in {}", display_folder(folder)),
            };
            let mut filter = self.filter.clone();
            let combo = ComboBox::from_id_salt("filter")
                .selected_text(filter_text(&filter))
                .width(200.0)
                .show_ui(ui, |ui| {
                    let options = [Filter::All, Filter::NotSaved]
                        .into_iter()
                        .chain(self.library.folders().iter().cloned().map(Filter::Folder));
                    for option in options {
                        let text = filter_text(&option);
                        ui.selectable_value(&mut filter, option, text);
                    }
                });
            combo.response.labelled_by(label.id);
            self.filter = filter;
        });
        ui.separator();

        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            if visible.is_empty() && self.listing == Loadable::Ready(()) {
                ui.label(if self.files.is_empty() {
                    "No recordings."
                } else {
                    "No recordings match."
                });
            }
            let (filter, library) = (&self.filter, &self.library);
            for row in self.files.iter().filter(|r| shown(filter, library, r)) {
                let id = &row.entry.id;
                ui.horizontal(|ui| {
                    let mut checked = self.checked.contains(id);
                    if ui
                        .checkbox(&mut checked, "")
                        .on_hover_text("Select for download")
                        .changed()
                    {
                        if checked {
                            self.checked.insert(id.clone());
                        } else {
                            self.checked.remove(id);
                        }
                    }
                    ui.vertical(|ui| {
                        let is_current = self.current.as_ref() == Some(id);
                        if ui
                            .selectable_label(is_current, RichText::new(row.name()).strong())
                            .clicked()
                        {
                            self.current = Some(id.clone());
                        }
                        let mut meta = row_meta(row);
                        if let Some(note) = self.library.note(id) {
                            meta += &format!(" · saved in {}", display_folder(note.folder()));
                        }
                        ui.label(RichText::new(meta).small().weak());
                    });
                });
                ui.add_space(2.0);
            }
        });
    }

    fn detail_view(&mut self, ui: &mut Ui) {
        let Some(row) = self
            .current
            .as_ref()
            .and_then(|id| self.files.iter().find(|r| &r.entry.id == id))
        else {
            ui.centered_and_justified(|ui| ui.label("Select a recording on the left."));
            return;
        };
        let id = row.entry.id.clone();
        let details = row.details().cloned();
        ui.heading(row.name());
        ui.add_space(4.0);

        match &row.details {
            Loadable::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Fetching details…");
                });
            }
            Loadable::Failed(e) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("Details failed: {e}"));
            }
            Loadable::Ready(d) => details_grid(ui, d),
        }
        ui.add_space(6.0);

        let ctx = ui.ctx().clone();
        ui.horizontal_wrapped(|ui| {
            for kind in ContentKind::ALL {
                let available = details.as_ref().is_none_or(|d| kind.available_in(d));
                if ui
                    .add_enabled(available, egui::Button::new(format!("Download {kind}")))
                    .clicked()
                {
                    self.start_download(&ctx, &id, kind);
                }
            }
            if ui.button("Download all 3").clicked() {
                for kind in ContentKind::ALL {
                    self.start_download(&ctx, &id, kind);
                }
            }
        });
        ui.horizontal_wrapped(|ui| match self.library.note(&id) {
            Some(note) => {
                let saved: Vec<&str> = note.saved.iter().map(|k| k.label()).collect();
                let saved = if saved.is_empty() {
                    "nothing yet".to_owned()
                } else {
                    saved.join(", ")
                };
                ui.label(format!(
                    "Note saved in {} ({saved})",
                    display_folder(note.folder())
                ));
                if note.folder() != self.target_folder {
                    let label = format!("Move note to {}", display_folder(&self.target_folder));
                    if ui.button(label).clicked() {
                        self.move_to_target(std::slice::from_ref(&id));
                    }
                }
            }
            None => {
                ui.label(format!(
                    "Not saved yet; downloads go to {}",
                    display_folder(&self.target_folder)
                ));
            }
        });
        for kind in ContentKind::ALL {
            match self.downloads.get(&(id.clone(), kind)) {
                None => {}
                Some(Loadable::Loading) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("Downloading {kind}…"));
                    });
                }
                Some(Loadable::Ready(path)) => {
                    ui.label(format!("Saved {kind} to {}", path.display()));
                }
                Some(Loadable::Failed(e)) => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!("Download of {kind} failed: {e}"),
                    );
                }
            }
        }

        ui.separator();
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Summary, "Summary");
            ui.selectable_value(&mut self.tab, Tab::Transcript, "Transcript");
        });
        ui.separator();

        let kind = match self.tab {
            Tab::Summary => ContentKind::Summary,
            Tab::Transcript => ContentKind::Transcript,
        };
        if let Some(d) = &details
            && !kind.available_in(d)
        {
            ui.label(format!("No {kind} for this recording."));
            return;
        }
        self.request_content(&ctx, &id, kind);
        let key = (id, kind);
        ScrollArea::vertical()
            .id_salt(("content", &key))
            .auto_shrink(false)
            .show(ui, |ui| match self.contents.get(&key) {
                None | Some(Loadable::Loading) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("Fetching {kind}…"));
                    });
                }
                Some(Loadable::Failed(e)) => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!("Fetching {kind} failed: {e}"),
                    );
                }
                Some(Loadable::Ready(text)) => match kind {
                    ContentKind::Summary => {
                        CommonMarkViewer::new().show(
                            ui,
                            &mut self.md_cache,
                            &summary_for_display(text),
                        );
                    }
                    _ => {
                        ui.label(text.as_str());
                    }
                },
            });
    }
}

fn details_grid(ui: &mut Ui, d: &FileDetails) {
    let yes_no = |b: bool| if b { "available" } else { "not available" };
    egui::Grid::new("details")
        .num_columns(2)
        .spacing([16.0, 4.0])
        .show(ui, |ui| {
            for (key, value) in [
                ("ID", d.id.as_str()),
                ("Created", &format_time(&d.created_at)),
                ("Started", &format_time(&d.start_at)),
                ("Duration", &d.duration),
                ("Serial number", &d.serial_number),
                ("Audio", yes_no(d.audio)),
                ("Transcript", yes_no(d.transcript)),
                ("Summary", yes_no(d.summary)),
            ] {
                ui.label(RichText::new(key).strong());
                ui.label(value);
                ui.end_row();
            }
        });
}

/// Whether `row` passes the list filter.
fn shown(filter: &Filter, library: &Library, row: &FileRow) -> bool {
    let note = library.note(&row.entry.id);
    match filter {
        Filter::All => true,
        Filter::NotSaved => note.is_none(),
        Filter::Folder(folder) => note.is_some_and(|n| n.folder().starts_with(folder)),
    }
}

/// One line under the name in the list: date, duration and what is available.
fn row_meta(row: &FileRow) -> String {
    match &row.details {
        Loadable::Ready(d) => {
            let (has, missing): (Vec<_>, Vec<_>) =
                ContentKind::ALL.iter().partition(|k| k.available_in(d));
            let join = |kinds: Vec<&ContentKind>| {
                kinds
                    .iter()
                    .map(|k| k.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut meta = format!("{} · {}", format_time(&d.start_at), d.duration);
            if !has.is_empty() {
                meta += &format!(" · has {}", join(has));
            }
            if !missing.is_empty() {
                meta += &format!(" · no {}", join(missing));
            }
            meta
        }
        Loadable::Loading => format!(
            "{} · {} · fetching details…",
            row.entry.date, row.entry.duration
        ),
        Loadable::Failed(e) => format!(
            "{} · {} · details failed: {e}",
            row.entry.date, row.entry.duration
        ),
    }
}

/// `2026-12-10T13:06:22.000Z` → `2026-12-10 13:06 UTC`.
fn format_time(iso: &str) -> String {
    match (iso.get(..10), iso.get(11..16)) {
        (Some(date), Some(time)) if iso.as_bytes().get(10) == Some(&b'T') => {
            format!("{date} {time} UTC")
        }
        _ => iso.to_owned(),
    }
}

/// Drops Plaud's empty app-only links (`[](plaud://…)`), which render as nothing useful.
fn summary_for_display(markdown: &str) -> String {
    markdown
        .lines()
        .filter(|l| !l.trim_start().starts_with("[](plaud://"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Saves one piece of content into the note folder `dir`, creating the note if needed.
fn download(
    backend: &dyn Backend,
    kind: ContentKind,
    dir: &Path,
    meta: &NoteMeta,
    cached: Option<String>,
) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // First, so the folder is recognized as this recording's note from now on.
    write_meta_if_missing(dir, meta)?;
    let id = meta.id.as_str();
    let (file, text) = match kind {
        ContentKind::Audio => return backend.download_audio(id, &dir.join(AUDIO_STEM)),
        ContentKind::Summary => (
            SUMMARY_FILE,
            cached.map_or_else(|| backend.summary(id), Ok)?,
        ),
        ContentKind::Transcript => (
            TRANSCRIPT_FILE,
            cached.map_or_else(|| backend.transcript(id), Ok)?,
        ),
    };
    let path = dir.join(file);
    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// `~/notes` → `$HOME/notes`.
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(home).join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_times() {
        assert_eq!(
            format_time("2026-12-10T13:06:22.000Z"),
            "2026-12-10 13:06 UTC"
        );
        assert_eq!(format_time("-"), "-");
    }

    #[test]
    fn hides_plaud_links() {
        let md = "[](plaud://image?x)\n\n# Title\ntext";
        assert_eq!(summary_for_display(md), "\n# Title\ntext");
    }
}
