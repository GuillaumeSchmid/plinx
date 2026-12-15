//! The egui user interface.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use egui::{
    Align, CentralPanel, CollapsingHeader, ComboBox, Context, Id, Key, KeyboardShortcut, Layout,
    MenuBar, Modal, Modifiers, Panel, RichText, ScrollArea, TextEdit, Ui, ViewportCommand,
};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

use crate::acp::{Assistant, Event, Sandbox, Task};
use crate::config::{Config, expand_home};
use crate::library::{
    AUDIO_STEM, Library, NoteMeta, ORIGINAL_SUMMARY_FILE, PROJECTS_DIR, REVIEW_FILE, SUMMARY_FILE,
    TRANSCRIPT_FILE, display_folder, parse_folder, write_id_if_missing, write_meta_if_missing,
};
use crate::plaud::{Backend, ContentKind, FileDetails, FileEntry, PAGE_SIZE, Result};
use crate::prompts;

type Job = Box<dyn FnOnce() + Send>;

/// Makes the backend for a `plaud` executable (an empty path: the default one).
type BackendFactory = Box<dyn Fn(&Path) -> Arc<dyn Backend>>;

/// Makes the assistant for an agent command (never called with an empty one).
type AssistantFactory = Box<dyn Fn(&str) -> Result<Arc<dyn Assistant>>>;

/// Opens the parameters dialog.
const PARAMETERS_SHORTCUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Comma);

/// Which of the app's executors runs a job.
#[derive(Clone, Copy)]
enum Pool {
    Background,
    Foreground,
    Sync,
}

/// One line of the conversation with Claude.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// The start of a request: what it is for, and the prompt sent.
    Request { title: String, prompt: String },
    /// What the agent did or said.
    Event(Event),
    /// The end of a request: Claude's final answer, or why it failed.
    Done(Result<String>),
}

/// What Claude is asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AgentJob {
    /// Correct the summary of the recording `id`.
    Review { id: String },
    /// Write the state of the projects in `notes/`.
    Projects,
}

/// The request Claude is working on.
struct AgentRun {
    number: u64,
    job: AgentJob,
    cancel: Arc<AtomicBool>,
}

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

/// What the user is editing in the parameters dialog, applied on OK.
struct Parameters {
    notes_root: String,
    plaud_bin: String,
    download_all_at_start: bool,
    agent_command: String,
    agent_model: String,
    /// Why the last OK was refused.
    error: Option<String>,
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
    Agent {
        run: u64,
        event: Event,
    },
    AgentDone {
        run: u64,
        result: Result<String>,
    },
}

pub struct PlinxApp {
    backend: Arc<dyn Backend>,
    /// Rebuilds `backend` when the `plaud` executable setting changes.
    make_backend: Option<BackendFactory>,
    /// Listing and details.
    background: Executor,
    /// What the user asked for: content to view and downloads.
    foreground: Executor,
    /// Downloads of everything not saved yet, at startup.
    sync: Executor,
    /// Requests to Claude, one at a time.
    agent: Executor,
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
    /// The `plaud` executable setting; empty for the default one.
    plaud_bin: PathBuf,
    /// The setting: download everything not saved yet, once per session.
    download_all_at_start: bool,
    /// Whether that download is still to do in this session.
    download_all_pending: bool,
    /// Whether the user was told that the notes folder is missing for it.
    missing_root_reported: bool,
    /// The command that starts the ACP agent; empty for none.
    agent_command: String,
    /// The Claude model; empty for the agent's default.
    agent_model: String,
    assistant: Option<Arc<dyn Assistant>>,
    /// Rebuilds `assistant` when the agent command changes.
    make_assistant: Option<AssistantFactory>,
    /// Every exchange with Claude in this session.
    conversation: Vec<Entry>,
    agent_run: Option<AgentRun>,
    runs: u64,
    /// Whether the conversation panel is open.
    conversation_open: bool,
    /// The parameters dialog, when open.
    parameters: Option<Parameters>,
    filter: Filter,
    new_folder_input: String,
    /// The outcome of the last folder operation.
    notice: Option<Result<String>>,
}

impl PlinxApp {
    /// An app that runs backend calls on worker threads, with the user's saved settings.
    /// `make_backend` builds the backend for the `plaud` executable setting (an empty
    /// path when there is none), at startup and whenever the user changes it.
    pub fn new<B: Backend>(make_backend: impl Fn(&Path) -> B + 'static) -> Self {
        let backend = make_backend(Path::new(""));
        let app = Self::with_executors(backend, false);
        let app = match Config::default_path() {
            Some(path) => app.with_config_file(path),
            None => app,
        };
        app.with_backend_factory(make_backend)
    }

    /// An app that runs backend calls inline, during the frame (for tests).
    pub fn new_inline(backend: impl Backend) -> Self {
        Self::with_executors(backend, true)
    }

    /// Loads settings from `path`, and saves them there when they change.
    pub fn with_config_file(mut self, path: PathBuf) -> Self {
        let config = Config::load(&path);
        self.config_path = Some(path);
        self.library = Library::scan(config.notes_root);
        self.target_folder = config.target_folder;
        self.download_all_at_start = config.download_all_at_start;
        self.download_all_pending = config.download_all_at_start;
        if config.plaud_bin != self.plaud_bin {
            self.plaud_bin = config.plaud_bin;
            self.rebuild_backend();
        }
        self.agent_command = config.agent_command;
        self.agent_model = config.agent_model;
        if self.make_assistant.is_some() {
            self.assistant = self.build_assistant(&self.agent_command).unwrap_or(None);
        }
        self
    }

    /// Uses `root` as the notes root, without saving it.
    pub fn with_notes_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.library = Library::scan(root.into());
        self.target_folder = PathBuf::new();
        self
    }

    /// Builds the backend with `make_backend` from the `plaud` executable setting (an
    /// empty path when there is none), now if there is one and whenever it changes.
    pub fn with_backend_factory<B: Backend>(
        mut self,
        make_backend: impl Fn(&Path) -> B + 'static,
    ) -> Self {
        self.make_backend = Some(Box::new(move |program| Arc::new(make_backend(program))));
        if !self.plaud_bin.as_os_str().is_empty() {
            self.rebuild_backend();
        }
        self
    }

    fn rebuild_backend(&mut self) {
        if let Some(make_backend) = &self.make_backend {
            self.backend = make_backend(&self.plaud_bin);
        }
    }

    /// Builds the assistant with `make_assistant` from the agent command setting, now and
    /// whenever it changes.
    pub fn with_assistant_factory<A: Assistant>(
        mut self,
        make_assistant: impl Fn(&str) -> Result<A> + 'static,
    ) -> Self {
        self.make_assistant = Some(Box::new(move |command| {
            Ok(Arc::new(make_assistant(command)?) as Arc<dyn Assistant>)
        }));
        self.assistant = self.build_assistant(&self.agent_command).unwrap_or(None);
        self
    }

    /// Uses `assistant` for Claude, whatever the agent command (for tests).
    pub fn with_assistant(mut self, assistant: impl Assistant) -> Self {
        self.assistant = Some(Arc::new(assistant));
        self
    }

    /// The assistant for `command`: none when it is empty.
    fn build_assistant(&self, command: &str) -> Result<Option<Arc<dyn Assistant>>> {
        match &self.make_assistant {
            _ if command.trim().is_empty() => Ok(None),
            Some(make) => make(command.trim()).map(Some),
            None => Ok(self.assistant.clone()),
        }
    }

    /// Whether to download everything not saved yet once the recordings are listed (not
    /// saved; the config file's setting otherwise).
    pub fn with_download_all_at_start(mut self, on: bool) -> Self {
        self.download_all_at_start = on;
        self.download_all_pending = on;
        self
    }

    /// An app with `backend`, whose jobs run on worker threads, or during the frame when
    /// `inline` (for tests).
    fn with_executors(backend: impl Backend, inline: bool) -> Self {
        let pool = |workers| {
            if inline {
                Executor::Inline
            } else {
                Executor::pool(workers)
            }
        };
        let (tx, rx) = channel();
        Self {
            backend: Arc::new(backend),
            make_backend: None,
            background: pool(4),
            foreground: pool(3),
            sync: pool(2),
            agent: pool(1),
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
            plaud_bin: PathBuf::new(),
            download_all_at_start: false,
            download_all_pending: false,
            missing_root_reported: false,
            agent_command: Config::default().agent_command,
            agent_model: Config::default().agent_model,
            assistant: None,
            make_assistant: None,
            conversation: Vec::new(),
            agent_run: None,
            runs: 0,
            conversation_open: false,
            parameters: None,
            filter: Filter::All,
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

    /// The `plaud` executable setting; empty for the default one.
    pub fn plaud_bin(&self) -> &Path {
        &self.plaud_bin
    }

    /// The agent command setting; empty for none.
    pub fn agent_command(&self) -> &str {
        &self.agent_command
    }

    /// Every exchange with Claude in this session.
    pub fn conversation(&self) -> &[Entry] {
        &self.conversation
    }

    /// Whether Claude is working on a request.
    pub fn agent_busy(&self) -> bool {
        self.agent_run.is_some()
    }

    /// Switches to another notes root, reads it and saves the setting.
    pub fn set_notes_root(&mut self, root: impl Into<PathBuf>) {
        self.library = Library::scan(root.into());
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

    /// Runs another `plaud` executable (empty: the default one), lists the recordings
    /// again with it and saves the setting.
    pub fn set_plaud_bin(&mut self, program: impl Into<PathBuf>) {
        self.plaud_bin = program.into();
        self.rebuild_backend();
        // Fetched again with the new executable: it may see other recordings, or work
        // where the previous one failed.
        self.contents.clear();
        self.started = false;
        self.save_config();
    }

    /// Opens the parameters dialog, filled with the current settings.
    pub fn open_parameters(&mut self) {
        self.parameters = Some(Parameters {
            notes_root: self.library.root().display().to_string(),
            plaud_bin: self.plaud_bin.display().to_string(),
            download_all_at_start: self.download_all_at_start,
            agent_command: self.agent_command.clone(),
            agent_model: self.agent_model.clone(),
            error: None,
        });
    }

    /// Applies what was typed in the parameters dialog.
    fn apply_parameters(&mut self, params: &Parameters) -> Result<()> {
        let root = expand_home(params.notes_root.trim());
        if root.as_os_str().is_empty() {
            return Err("choose a notes folder".to_owned());
        }
        let program = expand_home(params.plaud_bin.trim());
        // A bare name is looked up on PATH; a path must lead to the executable.
        if program.components().count() > 1 && !program.is_file() {
            return Err(format!("{} is not a file", program.display()));
        }
        let agent_command = params.agent_command.trim();
        let assistant = if agent_command == self.agent_command {
            None
        } else {
            Some(
                self.build_assistant(agent_command)
                    .map_err(|e| format!("Claude agent: {e}"))?,
            )
        };
        if root != self.library.root() {
            self.set_notes_root(root);
        }
        if program != self.plaud_bin {
            self.set_plaud_bin(program);
        }
        let download_all_at_start = params.download_all_at_start;
        if download_all_at_start != self.download_all_at_start {
            self.download_all_at_start = download_all_at_start;
            if !download_all_at_start {
                self.download_all_pending = false;
            }
            self.save_config();
        }
        if let Some(assistant) = assistant {
            self.assistant = assistant;
            agent_command.clone_into(&mut self.agent_command);
            self.save_config();
        }
        let agent_model = params.agent_model.trim();
        if agent_model != self.agent_model {
            agent_model.clone_into(&mut self.agent_model);
            self.save_config();
        }
        Ok(())
    }

    fn save_config(&mut self) {
        let Some(path) = &self.config_path else {
            return;
        };
        let config = Config {
            notes_root: self.library.root().to_owned(),
            target_folder: self.target_folder.clone(),
            plaud_bin: self.plaud_bin.clone(),
            download_all_at_start: self.download_all_at_start,
            agent_command: self.agent_command.clone(),
            agent_model: self.agent_model.clone(),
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
            if self
                .agent_run
                .as_ref()
                .is_some_and(|r| r.job == AgentJob::Review { id: id.clone() })
            {
                errors.push("Claude is still checking it".to_owned());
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
        pool: Pool,
        work: impl FnOnce(&dyn Backend) -> Msg + Send + 'static,
    ) {
        let backend = Arc::clone(&self.backend);
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let executor = match pool {
            Pool::Background => &self.background,
            Pool::Foreground => &self.foreground,
            Pool::Sync => &self.sync,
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
        self.spawn(ctx, Pool::Background, move |b| Msg::Page {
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
        // The saved file when there is one: it may have been corrected by Claude.
        let local = self.saved_file(id, kind);
        self.contents.insert(key, Loadable::Loading);
        let id = id.to_owned();
        self.spawn(ctx, Pool::Foreground, move |b| {
            let result = match (local, kind) {
                (Some(path), _) => std::fs::read_to_string(&path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display())),
                (None, ContentKind::Summary) => b.summary(&id),
                (None, ContentKind::Transcript) => b.transcript(&id),
                (None, ContentKind::Audio) => Err("audio cannot be displayed".to_owned()),
            };
            Msg::Content { id, kind, result }
        });
    }

    /// The file where the note of `id` keeps `kind`, if it is saved there.
    fn saved_file(&self, id: &str, kind: ContentKind) -> Option<PathBuf> {
        let note = self.library.note(id).filter(|n| n.saved.contains(&kind))?;
        let file = match kind {
            ContentKind::Summary => SUMMARY_FILE,
            ContentKind::Transcript => TRANSCRIPT_FILE,
            ContentKind::Audio => return None,
        };
        Some(self.library.root().join(&note.dir).join(file))
    }

    /// Downloads one piece of content of one recording into its note: the existing one,
    /// or a new one in the target folder.
    pub fn start_download(&mut self, ctx: &Context, id: &str, kind: ContentKind) {
        self.download_in(ctx, id, kind, Pool::Foreground);
    }

    fn download_in(&mut self, ctx: &Context, id: &str, kind: ContentKind, pool: Pool) {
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
        // What was fetched from Plaud to be shown, unless it was read from the note.
        let cached = match self.contents.get(&key) {
            Some(Loadable::Ready(text)) if self.saved_file(id, kind).is_none() => {
                Some(text.clone())
            }
            _ => None,
        };
        self.downloads.insert(key, Loadable::Loading);
        let id = id.to_owned();
        self.spawn(ctx, pool, move |b| {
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
                            self.spawn(ctx, Pool::Background, move |b| Msg::Details {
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
                Msg::Agent { run, event } if self.is_current_run(run) => self.add_event(event),
                Msg::AgentDone { run, result } if self.is_current_run(run) => {
                    self.agent_done(result);
                }
                Msg::Agent { .. } | Msg::AgentDone { .. } => {} // from a request given up
            }
        }
    }

    fn is_current_run(&self, run: u64) -> bool {
        self.agent_run.as_ref().is_some_and(|r| r.number == run)
    }

    /// Adds an event to the conversation: text follows the text before it, and a tool call
    /// update replaces the line of that tool call.
    fn add_event(&mut self, event: Event) {
        let last = self.conversation.last_mut();
        match (last, event) {
            (Some(Entry::Event(Event::Text(text))), Event::Text(more))
            | (Some(Entry::Event(Event::Thought(text))), Event::Thought(more)) => {
                text.push_str(&more);
            }
            (
                _,
                Event::Tool {
                    id,
                    title,
                    kind,
                    status,
                },
            ) => {
                let same_call = self.conversation.iter_mut().rev().find_map(|e| match e {
                    Entry::Event(Event::Tool { id: other, .. }) if *other == id => Some(e),
                    _ => None,
                });
                let entry = Entry::Event(Event::Tool {
                    id,
                    title,
                    kind,
                    status,
                });
                match same_call {
                    Some(line) => *line = entry,
                    None => self.conversation.push(entry),
                }
            }
            (_, event) => self.conversation.push(Entry::Event(event)),
        }
    }

    fn agent_done(&mut self, result: Result<String>) {
        let Some(run) = self.agent_run.take() else {
            return;
        };
        self.notice = Some(match (&run.job, &result) {
            (_, Err(e)) => Err(format!("Claude: {e}")),
            (AgentJob::Review { id }, Ok(_)) => {
                // Shown again from the corrected file.
                self.contents.remove(&(id.clone(), ContentKind::Summary));
                let name = self.recording_name(id);
                Ok(format!("Claude checked the summary of “{name}”"))
            }
            (AgentJob::Projects, Ok(_)) => Ok(format!(
                "Claude updated the project notes in {}",
                self.library.root().join(PROJECTS_DIR).display()
            )),
        });
        self.conversation.push(Entry::Done(result));
    }

    fn recording_name(&self, id: &str) -> String {
        self.files
            .iter()
            .find(|r| r.entry.id == id)
            .map_or(id, FileRow::name)
            .to_owned()
    }

    /// Whether Claude can check the summary of `id`: the reason it cannot, if not.
    fn review_blocker(&self, id: &str) -> Option<&'static str> {
        if self.assistant.is_none() {
            Some("Set the Claude agent in File > Parameters… first")
        } else if self.agent_run.is_some() {
            Some("Claude is busy with another request")
        } else if self
            .library
            .note(id)
            .is_none_or(|n| !n.saved.contains(&ContentKind::Summary))
        {
            Some("Download the summary first")
        } else {
            None
        }
    }

    /// Asks Claude to correct the summary of the recording `id`, using the other notes.
    pub fn check_summary(&mut self, ctx: &Context, id: &str) {
        if let Some(why) = self.review_blocker(id) {
            self.notice = Some(Err(why.to_owned()));
            return;
        }
        let root = self.library.root().to_owned();
        let note_dir = self.library.note(id).expect("checked above").dir.clone();
        let dir = root.join(&note_dir);
        // Keep what Plaud made, once.
        let original = dir.join(ORIGINAL_SUMMARY_FILE);
        if !original.exists()
            && let Err(e) = std::fs::copy(dir.join(SUMMARY_FILE), &original)
        {
            self.notice = Some(Err(format!("cannot keep the original summary: {e}")));
            return;
        }
        let name = self.recording_name(id);
        let sandbox = Sandbox::new(&root, &[&note_dir.join(SUMMARY_FILE)]);
        let prompt = prompts::review_summary(sandbox.root(), &note_dir, &name);
        let title = format!("Check the summary of “{name}”");
        let job = AgentJob::Review { id: id.to_owned() };
        self.start_agent(
            ctx,
            job,
            title,
            prompt,
            sandbox,
            Some(dir.join(REVIEW_FILE)),
        );
    }

    /// Asks Claude to write the state of every project into `notes/`, one file per subject.
    pub fn update_projects(&mut self, ctx: &Context) {
        let root = self.library.root().to_owned();
        let blocker = if self.assistant.is_none() {
            Some("Set the Claude agent in File > Parameters… first".to_owned())
        } else if self.agent_run.is_some() {
            Some("Claude is busy with another request".to_owned())
        } else if !root.is_dir() {
            Some(format!("{} does not exist", root.display()))
        } else {
            None
        };
        if let Some(why) = blocker {
            self.notice = Some(Err(why));
            return;
        }
        let sandbox = Sandbox::new(&root, &[Path::new(PROJECTS_DIR)]);
        let prompt = prompts::update_projects(sandbox.root());
        let title = "Update the project notes".to_owned();
        self.start_agent(ctx, AgentJob::Projects, title, prompt, sandbox, None);
    }

    /// Runs a request on the agent executor; its answer is saved to `answer_file` if given.
    fn start_agent(
        &mut self,
        ctx: &Context,
        job: AgentJob,
        title: String,
        prompt: String,
        sandbox: Sandbox,
        answer_file: Option<PathBuf>,
    ) {
        let Some(assistant) = self.assistant.clone() else {
            return;
        };
        self.runs += 1;
        let run = self.runs;
        let cancel = Arc::new(AtomicBool::new(false));
        self.agent_run = Some(AgentRun {
            number: run,
            job,
            cancel: Arc::clone(&cancel),
        });
        self.conversation.push(Entry::Request {
            title,
            prompt: prompt.clone(),
        });
        self.conversation_open = true;
        let model = Some(self.agent_model.clone()).filter(|m| !m.is_empty());
        let task = Task {
            prompt,
            sandbox,
            model,
            cancel,
        };
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        self.agent.spawn(Box::new(move || {
            let mut on_event = |event| {
                let _ = tx.send(Msg::Agent { run, event });
                ctx.request_repaint();
            };
            let result = assistant.run(&task, &mut on_event).and_then(|answer| {
                if let Some(path) = answer_file {
                    std::fs::write(&path, format!("{answer}\n"))
                        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                }
                Ok(answer)
            });
            let _ = tx.send(Msg::AgentDone { run, result });
            ctx.request_repaint();
        }));
    }

    /// Asks Claude to stop.
    pub fn cancel_agent(&mut self) {
        if let Some(run) = &self.agent_run {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Once per session, when the recordings and their details are known and the notes
    /// folder exists: downloads everything not saved yet, each recording into its note,
    /// and gives every existing note its id file.
    fn download_all(&mut self, ctx: &Context) {
        let listed = self.listing == Loadable::Ready(())
            && self.files.iter().all(|r| r.details != Loadable::Loading);
        if !self.download_all_pending || !listed {
            return;
        }
        let root = self.library.root().to_owned();
        if !root.is_dir() {
            if !self.missing_root_reported {
                self.missing_root_reported = true;
                self.notice = Some(Err(format!(
                    "Not downloading all recordings: {} does not exist \
                     (create it or choose another one in File > Parameters…)",
                    root.display()
                )));
            }
            return;
        }
        self.download_all_pending = false;
        let mut todo = Vec::new();
        let mut errors = Vec::new();
        for row in &self.files {
            let Some(details) = row.details() else {
                continue; // details failed: what is available is unknown
            };
            let id = &row.entry.id;
            let note = self.library.note(id);
            if let Some(note) = note
                && let Err(e) = write_id_if_missing(&root.join(&note.dir), id)
            {
                errors.push(e);
            }
            for kind in ContentKind::ALL {
                let saved = note.is_some_and(|n| n.saved.contains(&kind));
                if kind.available_in(details)
                    && !saved
                    && !self.downloads.contains_key(&(id.clone(), kind))
                {
                    todo.push((id.clone(), kind));
                }
            }
        }
        self.notice = match (errors.first(), todo.len()) {
            (Some(e), _) => Some(Err(e.clone())),
            (None, 0) => Some(Ok("All recordings are saved".to_owned())),
            (None, n) => Some(Ok(format!(
                "Downloading {n} missing file(s) into {}",
                root.display()
            ))),
        };
        for (id, kind) in todo {
            self.download_in(ctx, &id, kind, Pool::Sync);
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
        self.download_all(&ctx);
        if self.parameters.is_none() && ctx.input_mut(|i| i.consume_shortcut(&PARAMETERS_SHORTCUT))
        {
            self.open_parameters();
        }

        Panel::top("top").show(ui, |ui| self.top_bar(ui));
        Panel::bottom("actions").show(ui, |ui| self.actions_bar(ui));
        Panel::left("files")
            .default_size(480.0)
            .min_size(280.0)
            .show(ui, |ui| self.file_list(ui));
        let mut open = self.conversation_open;
        Panel::right("conversation")
            .default_size(440.0)
            .min_size(260.0)
            .show_collapsible(ui, &mut open, |ui| self.conversation_view(ui));
        self.conversation_open = open;
        CentralPanel::default().show(ui, |ui| self.detail_view(ui));
        self.parameters_dialog(&ctx);
    }

    fn menu_bar(&mut self, ui: &mut Ui) {
        MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                let shortcut = ui.ctx().format_shortcut(&PARAMETERS_SHORTCUT);
                if ui
                    .add(egui::Button::new("Parameters…").shortcut_text(shortcut))
                    .clicked()
                {
                    self.open_parameters();
                }
                if ui.button("Rescan notes folder").clicked() {
                    self.set_notes_root(self.library.root().to_owned());
                }
                ui.separator();
                if ui.button("Quit").clicked() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Close);
                }
            });
            ui.menu_button("Claude", |ui| {
                let ctx = ui.ctx().clone();
                let current = self.current.clone().unwrap_or_default();
                let blocker = self
                    .current
                    .as_ref()
                    .map_or(Some("Select a recording first"), |id| {
                        self.review_blocker(id)
                    });
                let check = ui
                    .add_enabled(
                        blocker.is_none(),
                        egui::Button::new("Check the summary of the selected recording"),
                    )
                    .on_disabled_hover_text(blocker.unwrap_or_default());
                if check.clicked() {
                    self.check_summary(&ctx, &current);
                }
                let idle = self.assistant.is_some() && self.agent_run.is_none();
                let projects_label = format!("Update the project notes in {PROJECTS_DIR}/");
                if ui
                    .add_enabled(idle, egui::Button::new(projects_label))
                    .clicked()
                {
                    self.update_projects(&ctx);
                }
                ui.separator();
                ui.checkbox(&mut self.conversation_open, "Show the conversation");
            });
        });
    }

    /// The conversation with Claude: every request, with what Claude did and said.
    fn conversation_view(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.heading("Claude");
            if self.agent_run.is_some() {
                ui.spinner();
                ui.label("Working…");
                if ui.button("Cancel").clicked() {
                    self.cancel_agent();
                }
            } else if !self.conversation.is_empty() && ui.button("Clear").clicked() {
                self.conversation.clear();
            }
        });
        ui.separator();
        if self.assistant.is_none() {
            ui.label("No Claude agent: set one in File > Parameters….");
        } else if self.conversation.is_empty() {
            ui.label("Use the Claude menu, or “Check summary with Claude” on a saved note.");
        }
        let root = self.library.root().to_owned();
        let canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
        let show_path = |path: &Path| {
            path.strip_prefix(&canonical)
                .or_else(|_| path.strip_prefix(&root))
                .unwrap_or(path)
                .display()
                .to_string()
        };
        let error = ui.visuals().error_fg_color;
        ScrollArea::vertical()
            .id_salt("conversation")
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for (i, entry) in self.conversation.iter().enumerate() {
                    match entry {
                        Entry::Request { title, prompt } => {
                            if i > 0 {
                                ui.separator();
                            }
                            ui.label(RichText::new(title).strong());
                            CollapsingHeader::new("Prompt sent to Claude")
                                .id_salt(("prompt", i))
                                .default_open(true)
                                .show(ui, |ui| {
                                    ui.label(RichText::new(prompt).small().weak());
                                });
                        }
                        Entry::Event(event) => match event {
                            Event::Info(text) => {
                                ui.label(RichText::new(text).small().weak());
                            }
                            Event::Text(text) => {
                                CommonMarkViewer::new().show(ui, &mut self.md_cache, text);
                            }
                            Event::Thought(text) => {
                                ui.label(RichText::new(text).italics().weak());
                            }
                            Event::Plan(lines) => {
                                ui.label(RichText::new(lines.join("\n")).small());
                            }
                            Event::Tool {
                                title,
                                kind,
                                status,
                                ..
                            } => {
                                let kind = if kind.is_empty() { "tool" } else { kind };
                                ui.label(
                                    RichText::new(format!("{kind}: {title} ({status})"))
                                        .small()
                                        .monospace(),
                                );
                            }
                            Event::Read(path) => {
                                ui.label(
                                    RichText::new(format!("read {}", show_path(path)))
                                        .small()
                                        .weak(),
                                );
                            }
                            Event::Wrote(path) => {
                                ui.label(
                                    RichText::new(format!("wrote {}", show_path(path)))
                                        .small()
                                        .strong(),
                                );
                            }
                            Event::Allowed(what) => {
                                ui.label(RichText::new(format!("allowed: {what}")).small());
                            }
                            Event::Refused(what) => {
                                ui.colored_label(
                                    error,
                                    RichText::new(format!("refused: {what}")).small(),
                                );
                            }
                        },
                        Entry::Done(Ok(_)) => {
                            ui.label(RichText::new("Done.").strong());
                        }
                        Entry::Done(Err(e)) => {
                            ui.colored_label(error, format!("Failed: {e}"));
                        }
                    }
                }
            });
    }

    fn parameters_dialog(&mut self, ctx: &Context) {
        let Some(params) = &mut self.parameters else {
            return;
        };
        // `Some(true)` for OK, `Some(false)` for Cancel.
        let mut choice = None;
        Modal::new(Id::unique("parameters")).show(ctx, |ui| {
            ui.set_width(620.0);
            ui.heading("Parameters");
            ui.add_space(8.0);
            let mut entered = false;
            let hint = |ui: &mut Ui, text: &str| {
                ui.label("");
                ui.label(RichText::new(text).small().weak());
                ui.end_row();
            };
            egui::Grid::new("parameters_grid")
                .num_columns(2)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    for (label, value, hint_text, help) in [
                        (
                            "Notes folder:",
                            &mut params.notes_root,
                            "~/Documents/Plaud",
                            "Where audio, summaries and transcripts are saved, \
                             and where saved notes are looked for.",
                        ),
                        (
                            "Plaud executable:",
                            &mut params.plaud_bin,
                            "automatic",
                            "Path of the `plaud` command line tool. Empty: $PLAUD_BIN, \
                             else `plaud` on PATH, else the newest one installed with nvm.",
                        ),
                        (
                            "Claude agent (ACP):",
                            &mut params.agent_command,
                            "none",
                            "Command that starts an Agent Client Protocol agent, which checks \
                             summaries and writes the project notes. Claude Code: \
                             npx -y @agentclientprotocol/claude-agent-acp (it uses your \
                             `claude` login). Empty: no Claude.",
                        ),
                        (
                            "Claude model:",
                            &mut params.agent_model,
                            "the agent's default",
                            "Such as opus, sonnet or a full model id. Empty: the agent's \
                             default, which may need usage credits on your account.",
                        ),
                    ] {
                        let label = ui.label(label);
                        let edit = ui
                            .add(
                                TextEdit::singleline(value)
                                    .hint_text(hint_text)
                                    .desired_width(480.0),
                            )
                            .labelled_by(label.id);
                        entered |= edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        ui.end_row();
                        hint(ui, help);
                    }
                });
            ui.add_space(6.0);
            ui.checkbox(
                &mut params.download_all_at_start,
                "Download all recordings at startup",
            );
            ui.label(
                RichText::new(
                    "Once the recordings are listed, saves the audio, summary and transcript \
                     of each one that is not saved yet into its own folder of the notes folder.",
                )
                .small()
                .weak(),
            );
            if let Some(e) = &params.error {
                ui.add_space(4.0);
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("OK").clicked() || entered {
                    choice = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(false);
                }
            });
        });
        if choice.is_none() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            choice = Some(false);
        }
        match choice {
            None => {}
            Some(false) => self.parameters = None,
            Some(true) => {
                let params = Parameters {
                    notes_root: params.notes_root.clone(),
                    plaud_bin: params.plaud_bin.clone(),
                    download_all_at_start: params.download_all_at_start,
                    agent_command: params.agent_command.clone(),
                    agent_model: params.agent_model.clone(),
                    error: None,
                };
                match self.apply_parameters(&params) {
                    Ok(()) => self.parameters = None,
                    Err(e) => {
                        if let Some(params) = &mut self.parameters {
                            params.error = Some(e);
                        }
                    }
                }
                ctx.request_repaint();
            }
        }
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        self.menu_bar(ui);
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
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.toggle_value(&mut self.conversation_open, "Claude conversation");
                if self.agent_run.is_some() {
                    ui.spinner();
                }
            });
        });
        ui.add_space(2.0);
    }

    fn actions_bar(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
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
            ui.label(RichText::new(format!("of {}", self.library.root().display())).weak())
                .on_hover_text("Change the notes folder in File > Parameters…");
            ui.separator();
            let label = ui.label("New subfolder:");
            let edit = ui
                .add(
                    TextEdit::singleline(&mut self.new_folder_input)
                        .hint_text("Projects/Tweezer")
                        .desired_width(200.0),
                )
                .labelled_by(label.id);
            let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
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
                let blocker = self.review_blocker(&id);
                if ui
                    .add_enabled(
                        blocker.is_none(),
                        egui::Button::new("Check summary with Claude"),
                    )
                    .on_disabled_hover_text(blocker.unwrap_or_default())
                    .clicked()
                {
                    self.check_summary(&ctx, &id);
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
    write_id_if_missing(dir, &meta.id)?;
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
    // Once Claude corrected the summary, Plaud's version goes next to it, not over it.
    let file = match kind {
        ContentKind::Summary if dir.join(ORIGINAL_SUMMARY_FILE).exists() => ORIGINAL_SUMMARY_FILE,
        _ => file,
    };
    let path = dir.join(file);
    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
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
