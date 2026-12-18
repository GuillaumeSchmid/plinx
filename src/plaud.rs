//! Access to Plaud recordings through the `plaud` command line tool.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

/// Page size used when listing recordings (the CLI accepts up to 100).
pub const PAGE_SIZE: u32 = 100;
/// Characters per page when reading a text content (the CLI accepts up to 16000).
const TEXT_PAGE: u32 = 16000;
/// Items per page when reading a list content, such as a transcript (up to 500).
const ITEMS_PAGE: u32 = 500;

/// A page of recordings, and where the next one starts if there is one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub entries: Vec<FileEntry>,
    /// The cursor of the next page; `None` after the last one.
    pub next: Option<String>,
}

/// A recording in a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub id: String,
    /// Possibly truncated (by the old CLI table); the full name is in [`FileDetails`].
    pub name: String,
    /// `YYYY-MM-DD`.
    pub date: String,
    /// Such as `57m59s`.
    pub duration: String,
}

/// The details of a recording. Times are ISO 8601, such as `2026-12-10T13:06:22.000Z`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileDetails {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub start_at: String,
    pub duration: String,
    pub serial_number: String,
    pub audio: bool,
    pub transcript: bool,
    pub summary: bool,
}

/// The three things that can be downloaded for a recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ContentKind {
    Audio,
    Summary,
    Transcript,
}

impl ContentKind {
    pub const ALL: [ContentKind; 3] = [Self::Audio, Self::Summary, Self::Transcript];

    pub fn label(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Summary => "summary",
            Self::Transcript => "transcript",
        }
    }

    /// Whether `details` says this content exists.
    pub fn available_in(self, details: &FileDetails) -> bool {
        match self {
            Self::Audio => details.audio,
            Self::Summary => details.summary,
            Self::Transcript => details.transcript,
        }
    }
}

impl fmt::Display for ContentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

pub type Result<T> = std::result::Result<T, String>;

/// What uploading the vocabulary did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VocabularyUpload {
    /// Plaud has it; what the CLI said.
    Uploaded(String),
    /// Plaud cannot be given vocabulary this way (yet); why.
    Unsupported(String),
}

/// Everything the UI needs from Plaud. Implemented by [`CliBackend`], and by mocks in tests.
pub trait Backend: Send + Sync + 'static {
    /// A page of recordings, newest first: the first one without a cursor, the next ones
    /// with the cursor the previous page gave.
    fn list_page(&self, cursor: Option<&str>, page_size: u32) -> Result<Page>;
    fn details(&self, id: &str) -> Result<FileDetails>;
    /// The AI summary, as markdown.
    fn summary(&self, id: &str) -> Result<String>;
    /// The transcript, as text.
    fn transcript(&self, id: &str) -> Result<String>;
    /// Download the audio to `dest_stem` plus an extension chosen by the backend;
    /// returns the written path.
    fn download_audio(&self, id: &str, dest_stem: &Path) -> Result<PathBuf>;
    /// Sends the custom vocabulary in `file` (one term per line) to Plaud.
    fn upload_vocabulary(&self, file: &Path) -> Result<VocabularyUpload> {
        let _ = file;
        Ok(VocabularyUpload::Unsupported(
            "this backend cannot upload vocabulary".to_owned(),
        ))
    }
}

/// Runs the `plaud` executable: its `recordings` commands, or for a CLI too old to have
/// them, the commands that came before (`files`, `file`, `summary`, `transcript`, `audio`).
/// Newer CLIs refuse those with some logins.
pub struct CliBackend {
    program: PathBuf,
    /// Whether the CLI has the `recordings` commands; asked once.
    has_recordings: OnceLock<bool>,
}

impl Default for CliBackend {
    /// Runs the `plaud` found by [`find_plaud`].
    fn default() -> Self {
        Self::new(find_plaud())
    }
}

impl CliBackend {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            has_recordings: OnceLock::new(),
        }
    }

    fn has_recordings(&self) -> bool {
        *self.has_recordings.get_or_init(|| {
            self.run(&["recordings", "list", "--help"])
                .is_ok_and(|help| help.contains("--cursor"))
        })
    }

    /// Runs a command that prints JSON with `--json`, and parses it.
    fn run_json(&self, args: &[&str]) -> Result<Value> {
        let mut full = args.to_vec();
        full.push("--json");
        parse_json(&self.run(&full)?)
    }

    /// `plaud recordings get <id>`, with temporary download links if `links`.
    fn recording(&self, id: &str, links: bool) -> Result<Value> {
        let mut args = vec!["recordings", "get", id];
        if links {
            args.push("--download-links");
        }
        self.run_json(&args)
    }

    /// The whole of the content `kind` of the recording `id`, page after page.
    fn content(&self, id: &str, kind: ContentKind) -> Result<String> {
        let recording = self.recording(id, false)?;
        let content_id = content_id(&recording, kind)?;
        let limit = match kind {
            ContentKind::Summary => TEXT_PAGE,
            _ => ITEMS_PAGE,
        }
        .to_string();
        let mut out = String::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut args = vec![
                "recordings",
                "content",
                id,
                "--content-id",
                &content_id,
                "--limit",
                &limit,
            ];
            if let Some(cursor) = &cursor {
                args.extend(["--cursor", cursor]);
            }
            let page = self.run_json(&args)?;
            out += &content_text(&page);
            cursor = next_cursor(&page);
            if cursor.is_none() {
                return Ok(out);
            }
        }
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let output = node_command(&self.program)
            .args(args)
            .env("NO_COLOR", "1")
            .env("PLAUD_NO_UPDATE_NOTIFIER", "1")
            .output()
            .map_err(|e| format!("cannot run `{}`: {e}", self.program.display()))?;
        let stdout = strip_ansi(&String::from_utf8_lossy(&output.stdout));
        if output.status.success() {
            Ok(stdout)
        } else {
            let stderr = strip_ansi(&String::from_utf8_lossy(&output.stderr));
            Err(error_message(&stderr, &stdout, args))
        }
    }

    /// Runs a command that writes its result with `-o <file>` and returns the file content.
    fn run_to_string(&self, args: &[&str]) -> Result<String> {
        let tmp = temp_path("plinx");
        let tmp_str = tmp.to_string_lossy().into_owned();
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["-o", &tmp_str]);
        let result = self
            .run(&full)
            .and_then(|_| std::fs::read_to_string(&tmp).map_err(|e| e.to_string()));
        let _ = std::fs::remove_file(&tmp);
        result
    }
}

impl Backend for CliBackend {
    fn list_page(&self, cursor: Option<&str>, page_size: u32) -> Result<Page> {
        let size = page_size.to_string();
        if !self.has_recordings() {
            // The old CLI counts pages from 1.
            let page: u32 = cursor.and_then(|c| c.parse().ok()).unwrap_or(1);
            let page_text = page.to_string();
            let args = ["files", "--page", &page_text, "--page-size", &size];
            let entries = parse_files_table(&self.run(&args)?);
            let next = (entries.len() >= page_size as usize).then(|| (page + 1).to_string());
            return Ok(Page { entries, next });
        }
        let mut args = vec!["recordings", "list", "--limit", &size];
        if let Some(cursor) = cursor {
            args.extend(["--cursor", cursor]);
        }
        parse_recordings_page(&self.run_json(&args)?)
    }

    fn details(&self, id: &str) -> Result<FileDetails> {
        if !self.has_recordings() {
            return parse_details(&self.run(&["file", id])?);
        }
        parse_recording(&self.recording(id, false)?)
    }

    fn summary(&self, id: &str) -> Result<String> {
        if !self.has_recordings() {
            return self.run_to_string(&["summary", id]);
        }
        self.content(id, ContentKind::Summary)
    }

    fn transcript(&self, id: &str) -> Result<String> {
        if !self.has_recordings() {
            return self.run_to_string(&["transcript", id]);
        }
        self.content(id, ContentKind::Transcript)
    }

    fn download_audio(&self, id: &str, dest_stem: &Path) -> Result<PathBuf> {
        let (url, extension) = if self.has_recordings() {
            audio_link(&self.recording(id, true)?)?
        } else {
            let url = parse_audio_url(&self.run(&["audio", id])?)?;
            let extension = url_extension(&url).unwrap_or("ogg").to_owned();
            (url, extension)
        };
        let dest = dest_stem.with_extension(extension);
        download_url(&url, &dest)?;
        Ok(dest)
    }

    /// No plaud CLI has a vocabulary command yet (0.3.21). This one uses it as soon as the
    /// CLI has one: `plaud vocabulary <set|replace|upload|import|sync>`, with the file as
    /// `--file <path>` if the command has that option, else as its argument. To check
    /// against the real command when it comes.
    fn upload_vocabulary(&self, file: &Path) -> Result<VocabularyUpload> {
        if !has_command(&self.run(&["--help"])?, "vocabulary") {
            return Ok(VocabularyUpload::Unsupported(
                "the plaud CLI has no vocabulary command yet".to_owned(),
            ));
        }
        let help = self.run(&["vocabulary", "--help"])?;
        let Some(sub) = ["set", "replace", "upload", "import", "sync"]
            .into_iter()
            .find(|sub| has_command(&help, sub))
        else {
            return Err(format!(
                "Plinx does not know this plaud vocabulary command: {}",
                help.trim()
            ));
        };
        let path = file.to_string_lossy();
        let mut args = vec!["vocabulary", sub];
        if self.run(&["vocabulary", sub, "--help"])?.contains("--file") {
            args.push("--file");
        }
        args.push(&path);
        let out = self.run(&args)?;
        Ok(VocabularyUpload::Uploaded(out.trim().to_owned()))
    }
}

/// The `plaud` executable to run: `plaud` itself when it is on PATH, else the one of the
/// newest Node version installed with nvm (`$NVM_DIR`, else `~/.nvm`), which is not on
/// PATH when the app is started from a desktop launcher.
pub fn find_plaud() -> PathBuf {
    find_program("plaud")
}

/// The executable `name` (such as `plaud` or `npx`): `name` itself when it is on PATH, else
/// the one of the newest Node version installed with nvm that has it, else `name`.
pub fn find_program(name: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    if find_in_path(name, &path).is_some() {
        return PathBuf::from(name);
    }
    let nvm_dirs = std::env::var_os("NVM_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain(crate::config::home().map(|h| h.join(".nvm")));
    nvm_dirs
        .filter_map(|dir| find_in_nvm(&dir, name))
        .next()
        .unwrap_or_else(|| PathBuf::from(name))
}

/// A command running `program`. An npm-installed program is a `#!/usr/bin/env node`
/// script: its own folder goes first on PATH, so it runs with the `node` installed next to
/// it (as nvm does), and so do the programs it starts.
pub fn node_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    if let Some(dir) = program.parent().filter(|d| d.is_absolute()) {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(dir.to_owned()).chain(std::env::split_paths(&path));
        if let Ok(path) = std::env::join_paths(dirs) {
            command.env("PATH", path);
        }
    }
    command
}

/// The executable `name` in one of the folders of the PATH-like list `path`.
fn find_in_path(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// `<nvm_dir>/versions/node/v<X.Y.Z>/bin/<name>`, for the highest version that has one.
fn find_in_nvm(nvm_dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(nvm_dir.join("versions").join("node"))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let version = parse_node_version(&entry.file_name().to_string_lossy())?;
            let program = entry.path().join("bin").join(name);
            is_executable(&program).then_some((version, program))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, program)| program)
}

/// `v24.13.0` → `(24, 13, 0)`.
fn parse_node_version(name: &str) -> Option<(u64, u64, u64)> {
    let mut parts = name.strip_prefix('v')?.split('.').map(|p| p.parse().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Streams `url` to `dest`, through a `.part` file so a failed download leaves nothing behind.
fn download_url(url: &str, dest: &Path) -> Result<()> {
    let part = dest.with_extension("part");
    let result = (|| -> std::result::Result<(), Box<dyn std::error::Error>> {
        let response = ureq::get(url).call()?;
        let mut reader = response.into_body().into_reader();
        let mut file = std::fs::File::create(&part)?;
        io::copy(&mut reader, &mut file)?;
        file.sync_all()?;
        std::fs::rename(&part, dest)?;
        Ok(())
    })();
    result.map_err(|e| {
        let _ = std::fs::remove_file(&part);
        format!("audio download failed: {e}")
    })
}

fn error_message(stderr: &str, stdout: &str, args: &[&str]) -> String {
    // The CLI reports errors as `✗ [CODE] message`, after a spinner line.
    let lines = || stderr.lines().chain(stdout.lines()).map(str::trim);
    lines()
        .find(|l| l.starts_with('✗'))
        .map(|l| l.trim_start_matches('✗').trim().to_owned())
        .or_else(|| lines().rfind(|l| !l.is_empty()).map(str::to_owned))
        .unwrap_or_else(|| format!("`plaud {}` failed", args.join(" ")))
}

fn temp_path(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{prefix}-{}-{n}.tmp", std::process::id()))
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // Skip parameters up to the final byte (0x40..=0x7e).
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// Whether the help text of a command lists the subcommand `name`.
fn has_command(help: &str, name: &str) -> bool {
    help.lines().any(|line| {
        line.trim_start()
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '|', '[', '<']))
    })
}

/// The JSON printed by a `--json` command (some CLIs print a line before it).
fn parse_json(out: &str) -> Result<Value> {
    let start = out.find('{').ok_or("the plaud CLI printed no JSON")?;
    serde_json::from_str(&out[start..]).map_err(|e| format!("unexpected plaud CLI output: {e}"))
}

/// The cursor of the next page of a listing or content, if there is one.
fn next_cursor(page: &Value) -> Option<String> {
    let complete = page["complete"]
        .as_bool()
        .or(page["coverage"]["complete"].as_bool());
    page["next_cursor"]
        .as_str()
        .or(page["next"]["cursor"].as_str())
        .filter(|c| !c.is_empty() && complete != Some(true))
        .map(str::to_owned)
}

/// Parses `plaud recordings list --json`.
pub fn parse_recordings_page(page: &Value) -> Result<Page> {
    let recordings = page["recordings"]
        .as_array()
        .ok_or("unexpected plaud CLI output: no recordings")?;
    let entries = recordings
        .iter()
        .filter_map(|r| {
            let start = r["start_at_ms"].as_i64().or(r["created_at_ms"].as_i64());
            Some(FileEntry {
                id: r["file_id"].as_str()?.to_owned(),
                name: r["name"].as_str().unwrap_or_default().to_owned(),
                date: start
                    .map(|ms| iso_from_ms(ms)[..10].to_owned())
                    .unwrap_or_default(),
                duration: r["duration_ms"]
                    .as_i64()
                    .map(format_duration)
                    .unwrap_or_default(),
            })
        })
        .collect();
    Ok(Page {
        entries,
        next: next_cursor(page),
    })
}

/// The content of `kind` in the inventory of `plaud recordings get --json`, if available.
fn find_content(recording: &Value, kind: ContentKind) -> Option<&Value> {
    let types: &[&str] = match kind {
        ContentKind::Audio => &["AUDIO"],
        ContentKind::Summary => &["SUMMARY"],
        ContentKind::Transcript => &["TRANSCRIPT", "POLISHED_TRANSCRIPT"],
    };
    let contents = recording["contents"].as_array()?;
    types.iter().find_map(|t| {
        contents.iter().find(|c| {
            c["content_type"] == *t
                // Audio is not readable as content, only downloadable.
                && (kind == ContentKind::Audio || c["availability"] == "available")
        })
    })
}

fn content_id(recording: &Value, kind: ContentKind) -> Result<String> {
    find_content(recording, kind)
        .and_then(|c| c["content_id"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| format!("no {kind} for this recording"))
}

/// Parses `plaud recordings get --json`.
pub fn parse_recording(recording: &Value) -> Result<FileDetails> {
    let meta = &recording["metadata"];
    let id = meta["file_id"]
        .as_str()
        .ok_or("unexpected plaud CLI output: no file id")?;
    let time = |key: &str| meta[key].as_i64().map(iso_from_ms).unwrap_or_default();
    let start_at = Some(time("start_at_ms"))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| time("created_at_ms"));
    Ok(FileDetails {
        id: id.to_owned(),
        name: meta["name"].as_str().unwrap_or_default().to_owned(),
        created_at: time("created_at_ms"),
        start_at,
        duration: meta["duration_ms"]
            .as_i64()
            .map(format_duration)
            .unwrap_or_default(),
        serial_number: String::new(),
        audio: find_content(recording, ContentKind::Audio).is_some(),
        transcript: find_content(recording, ContentKind::Transcript).is_some(),
        summary: find_content(recording, ContentKind::Summary).is_some(),
    })
}

/// The download link of the audio in `plaud recordings get --download-links --json`, and
/// the file extension for it.
pub fn audio_link(recording: &Value) -> Result<(String, String)> {
    let audio = find_content(recording, ContentKind::Audio).ok_or("no audio for this recording")?;
    let url = audio["download_url"]
        .as_str()
        .filter(|u| !u.is_empty())
        .ok_or("no download link for the audio (the login may lack the file-audio permission)")?;
    let extension = match audio["mime_type"].as_str() {
        Some(mime) if mime.starts_with("audio/") => match &mime["audio/".len()..] {
            "mpeg" => "mp3",
            "mp4" | "x-m4a" => "m4a",
            other => other,
        },
        _ => url_extension(url).unwrap_or("ogg"),
    };
    Ok((url.to_owned(), extension.to_owned()))
}

/// The text of a page of `plaud recordings content --json`: text as is, transcript items
/// as `[mm:ss - mm:ss] Speaker: text` lines.
pub fn content_text(page: &Value) -> String {
    if let Some(text) = page["text"].as_str() {
        return text.to_owned();
    }
    let items = page["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    items
        .iter()
        .map(|item| {
            let time = |key: &str| item[key].as_i64().map(clock).unwrap_or_default();
            let speaker = item["speaker"]
                .as_str()
                .or(item["original_speaker"].as_str())
                .unwrap_or_default();
            let text = item["content"].as_str().unwrap_or_default();
            format!(
                "[{} - {}] {speaker}: {text}\n",
                time("start_time"),
                time("end_time")
            )
        })
        .collect()
}

/// `62_000` ms → `01:02`; `3_723_000` → `1:02:03`.
fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// `3_479_780` ms → `57m59s` (like the old CLI, seconds are not rounded up);
/// `3_723_000` → `1h02m03s`.
pub fn format_duration(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m{s:02}s"),
        _ => format!("{h}h{m:02}m{s:02}s"),
    }
}

/// Unix milliseconds → `2026-12-10T13:06:22.000Z`.
pub fn iso_from_ms(ms: i64) -> String {
    let (days, ms_of_day) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let s = ms_of_day / 1000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        s / 3600,
        s / 60 % 60,
        s % 60,
        ms_of_day % 1000
    )
}

/// Parses the table printed by `plaud files`.
pub fn parse_files_table(out: &str) -> Vec<FileEntry> {
    out.lines()
        .skip_while(|l| !l.trim_start().starts_with('─'))
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|line| {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            if tokens.len() < 3 {
                return None;
            }
            let (id, rest) = tokens.split_first()?;
            let (duration, rest) = rest.split_last()?;
            let (date, name) = rest.split_last()?;
            Some(FileEntry {
                id: (*id).to_owned(),
                name: name.join(" "),
                date: (*date).to_owned(),
                duration: (*duration).to_owned(),
            })
        })
        .collect()
}

/// Parses the `key: value` block printed by `plaud file <id>`.
pub fn parse_details(out: &str) -> Result<FileDetails> {
    let mut d = FileDetails::default();
    for line in out.lines() {
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let value = value.trim().to_owned();
        let available = value == "available";
        match key.trim() {
            "id" => d.id = value,
            "name" => d.name = value,
            "created_at" => d.created_at = value,
            "start_at" => d.start_at = value,
            "duration" => d.duration = value,
            "serial_number" => d.serial_number = value,
            "audio" => d.audio = available,
            "transcript" => d.transcript = available,
            "summary" => d.summary = available,
            _ => {}
        }
    }
    if d.id.is_empty() {
        Err("unexpected output from `plaud file`".to_owned())
    } else {
        Ok(d)
    }
}

/// Extracts the URL printed by `plaud audio <id>`.
pub fn parse_audio_url(out: &str) -> Result<String> {
    out.lines()
        .map(str::trim)
        .find(|l| l.starts_with("https://") || l.starts_with("http://"))
        .map(str::to_owned)
        .ok_or_else(|| "no audio URL in `plaud audio` output".to_owned())
}

/// The file extension of the URL's path, e.g. `ogg`.
pub fn url_extension(url: &str) -> Option<&str> {
    let path = url.split(['?', '#']).next()?;
    let file = path.rsplit('/').next()?;
    let (_, ext) = file.rsplit_once('.')?;
    (!ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .then_some(ext)
}

/// Turns a recording name into a safe directory name.
pub fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim();
    if cleaned.is_empty() {
        "recording".to_owned()
    } else {
        cleaned.chars().take(120).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: &str = "- Fetching files...

Files on this page: 2

  ID                                  NAME                                  DATE          DURATION
  ──────────────────────────────────────────────────────────────────────────────────────────────────
  f_01a26045406b752ca83a1be62983ab6e  12-10 Atelier d’architecture: Séque…  2026-12-10    57m59s
  f_01a232a7579878048892bf0ea6be8be7  12-01 Atelier d’architecture: Repré…  2026-12-01    1h22m

Page 1
";

    const DETAILS: &str = "File Details:

  id:           f_01a26045406b752ca83a1be62983ab6e
  name:         12-10 Atelier d’architecture: Séquences
  created_at:   2026-12-10T13:06:22.000Z
  start_at:     2026-12-10T13:06:22.000Z
  duration:     57m59s
  serial_number: -
  audio:        available
  transcript:   available
  summary:      unavailable
";

    #[test]
    fn parses_files_table() {
        let files = parse_files_table(FILES);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].id, "f_01a26045406b752ca83a1be62983ab6e");
        assert_eq!(files[0].name, "12-10 Atelier d’architecture: Séque…");
        assert_eq!(files[0].date, "2026-12-10");
        assert_eq!(files[1].duration, "1h22m");
    }

    #[test]
    fn parses_empty_table() {
        assert!(parse_files_table("Files on this page: 0\n\nPage 3\n").is_empty());
    }

    #[test]
    fn parses_details() {
        let d = parse_details(DETAILS).unwrap();
        assert_eq!(d.name, "12-10 Atelier d’architecture: Séquences");
        assert_eq!(d.start_at, "2026-12-10T13:06:22.000Z");
        assert_eq!(d.serial_number, "-");
        assert!(d.audio && d.transcript && !d.summary);
    }

    #[test]
    fn parses_audio_url_and_extension() {
        let out = "Audio Download URL:\n\nhttps://x.s3.amazonaws.com/a/o_1.ogg?X-Amz-Date=1&b=c\n\nNote: …\n";
        let url = parse_audio_url(out).unwrap();
        assert_eq!(url_extension(&url), Some("ogg"));
        assert_eq!(url_extension("https://h/a/b?x=y.z"), None);
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_file_name("12-10 A: b/c"), "12-10 A_ b_c");
        assert_eq!(sanitize_file_name("  .. "), "recording");
    }

    #[cfg(unix)]
    fn executable(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn parses_node_versions() {
        assert_eq!(parse_node_version("v24.13.0"), Some((24, 13, 0)));
        assert_eq!(parse_node_version("24.13.0"), None);
        assert_eq!(parse_node_version("v24.13"), None);
        assert_eq!(parse_node_version("v24.13.0.1"), None);
    }

    #[cfg(unix)]
    #[test]
    fn finds_plaud_on_path_and_in_nvm() {
        let tmp = tempfile::tempdir().unwrap();
        let nvm = tmp.path().join("nvm");
        let node = nvm.join("versions/node");
        executable(&node.join("v9.0.0/bin/plaud"), "");
        executable(&node.join("v24.2.0/bin/plaud"), "");
        executable(&node.join("v24.10.0/bin/plaud"), "");
        std::fs::create_dir_all(node.join("v25.0.0/bin")).unwrap(); // no plaud there
        executable(&node.join("system/bin/plaud"), ""); // not a version
        assert_eq!(
            find_in_nvm(&nvm, "plaud"),
            Some(node.join("v24.10.0/bin/plaud"))
        );
        assert_eq!(find_in_nvm(&tmp.path().join("none"), "plaud"), None);

        let path =
            std::env::join_paths([tmp.path().join("none"), node.join("v9.0.0/bin")]).unwrap();
        assert_eq!(
            find_in_path("plaud", &path),
            Some(node.join("v9.0.0/bin/plaud"))
        );
        std::fs::write(tmp.path().join("plaud"), "").unwrap(); // not executable
        let path = std::env::join_paths([tmp.path()]).unwrap();
        assert_eq!(find_in_path("plaud", &path), None);
    }

    /// A `#!/usr/bin/env node` plaud runs with the `node` next to it, not the one on PATH.
    #[cfg(unix)]
    #[test]
    fn runs_plaud_with_its_own_node() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        executable(&bin.join("plaud"), "#!/usr/bin/env node\n");
        executable(&bin.join("node"), "#!/bin/sh\necho \"id: f_$3\"\n");
        let details = CliBackend::new(bin.join("plaud")).details("x").unwrap();
        assert_eq!(details.id, "f_x");
    }

    #[test]
    fn formats_times_and_durations() {
        assert_eq!(iso_from_ms(1_797_325_441_000), "2026-12-15T09:04:01.000Z");
        assert_eq!(iso_from_ms(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(iso_from_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_duration(3_479_780), "57m59s");
        assert_eq!(format_duration(3_723_000), "1h02m03s");
        assert_eq!(format_duration(45_900), "45s");
        assert_eq!(clock(62_000), "01:02");
        assert_eq!(clock(3_723_000), "1:02:03");
    }

    #[test]
    fn parses_recordings() {
        let page = serde_json::json!({
            "recordings": [
                {"file_id": "f_1", "name": "Weekly sync", "created_at_ms": 1_797_325_441_000_i64,
                 "duration_ms": 1_850_780},
                {"file_id": "f_2", "name": "Old", "created_at_ms": 951_782_400_123_i64,
                 "duration_ms": 45_000}],
            "next_cursor": "abc",
            "coverage": {"complete": false}});
        let parsed = parse_recordings_page(&page).unwrap();
        assert_eq!(parsed.next.as_deref(), Some("abc"));
        assert_eq!(
            parsed.entries[0],
            FileEntry {
                id: "f_1".into(),
                name: "Weekly sync".into(),
                date: "2026-12-15".into(),
                duration: "30m50s".into(),
            }
        );
        let last = serde_json::json!({"recordings": [], "coverage": {"complete": true}});
        assert_eq!(parse_recordings_page(&last).unwrap(), Page::default());
        assert!(parse_recordings_page(&serde_json::json!({})).is_err());
    }

    fn recording_json() -> Value {
        serde_json::json!({
            "metadata": {"file_id": "f_1", "name": "Weekly sync",
                "created_at_ms": 1_797_325_441_000_i64, "start_at_ms": 1_797_325_441_000_i64,
                "duration_ms": 1_850_780},
            "contents": [
                {"content_type": "AUDIO", "content_id": "c_a", "mime_type": "audio/ogg",
                 "availability": "unsupported",
                 "download_url": "https://example.com/a?sig=1"},
                {"content_type": "TRANSCRIPT", "content_id": "c_t", "availability": "available"},
                {"content_type": "SUMMARY", "content_id": "c_s", "availability": "processing"}]})
    }

    #[test]
    fn parses_a_recording() {
        let details = parse_recording(&recording_json()).unwrap();
        assert_eq!(details.id, "f_1");
        assert_eq!(details.start_at, "2026-12-15T09:04:01.000Z");
        assert_eq!(details.duration, "30m50s");
        assert!(details.audio && details.transcript && !details.summary);
        assert_eq!(
            content_id(&recording_json(), ContentKind::Transcript).unwrap(),
            "c_t"
        );
        assert_eq!(
            content_id(&recording_json(), ContentKind::Summary).unwrap_err(),
            "no summary for this recording"
        );
        assert_eq!(
            audio_link(&recording_json()).unwrap(),
            ("https://example.com/a?sig=1".to_owned(), "ogg".to_owned())
        );
    }

    #[test]
    fn reads_content_pages() {
        let text = serde_json::json!({"text": "# Sum", "next_cursor": "k", "complete": false});
        assert_eq!(content_text(&text), "# Sum");
        assert_eq!(next_cursor(&text).as_deref(), Some("k"));
        let items = serde_json::json!({"complete": true, "next_cursor": "ignored", "items": [
            {"start_time": 2230, "end_time": 62_590, "content": "Alors.", "speaker": "Ana",
             "original_speaker": "Speaker 1"},
            {"start_time": 3_723_000, "end_time": 3_724_000, "content": "Bye.",
             "original_speaker": "Speaker 2"}]});
        assert_eq!(
            content_text(&items),
            "[00:02 - 01:02] Ana: Alors.\n[1:02:03 - 1:02:04] Speaker 2: Bye.\n"
        );
        assert_eq!(next_cursor(&items), None);
    }

    #[test]
    fn uses_the_recordings_commands_when_the_cli_has_them() {
        let tmp = tempfile::tempdir().unwrap();
        let get = tmp.path().join("get.json");
        std::fs::write(
            &get,
            recording_json()
                .to_string()
                .replace("processing", "available"),
        )
        .unwrap();
        let script = format!(
            r##"#!/bin/sh
case "$*" in
  "recordings list --help") echo "  --cursor <cursor>  Continue" ;;
  "recordings list --limit 100 --json") echo '{{"recordings": [{{"file_id": "f_1"}}], "next_cursor": "p2"}}' ;;
  "recordings list --limit 100 --cursor p2 --json") echo '{{"recordings": [], "coverage": {{"complete": true}}}}' ;;
  "recordings get f_1 --json") echo "- Loading"; cat {get} ;;
  "recordings content f_1 --content-id c_s --limit 16000 --json") echo '{{"text": "# Sum", "next_cursor": "k"}}' ;;
  "recordings content f_1 --content-id c_s --limit 16000 --cursor k --json") echo '{{"text": "mary", "complete": true}}' ;;
  *) echo "✗ [UNSUPPORTED] $* is not available" >&2; exit 1 ;;
esac
"##,
            get = get.display()
        );
        executable(&tmp.path().join("plaud"), &script);
        let cli = CliBackend::new(tmp.path().join("plaud"));
        let first = cli.list_page(None, PAGE_SIZE).unwrap();
        assert_eq!(first.entries[0].id, "f_1");
        assert_eq!(first.next.as_deref(), Some("p2"));
        assert_eq!(
            cli.list_page(Some("p2"), PAGE_SIZE).unwrap(),
            Page::default()
        );
        assert!(cli.details("f_1").unwrap().summary);
        assert_eq!(cli.summary("f_1").unwrap(), "# Summary");
        assert_eq!(
            cli.transcript("f_1").unwrap_err(),
            "[UNSUPPORTED] recordings content f_1 --content-id c_t --limit 500 --json is not available"
        );
    }

    #[test]
    fn uploads_vocabulary_once_the_cli_can() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("vocabulary.txt");
        let plaud = tmp.path().join("plaud");
        // Today's CLI: no vocabulary command.
        executable(
            &plaud,
            "#!/bin/sh\nprintf '%s\\n' 'Commands:' '  recordings      Read V2' '  version'\n",
        );
        assert_eq!(
            CliBackend::new(&plaud).upload_vocabulary(&file).unwrap(),
            VocabularyUpload::Unsupported("the plaud CLI has no vocabulary command yet".into())
        );
        // A future one.
        let script = format!(
            r#"#!/bin/sh
case "$*" in
  "--help") echo "  vocabulary [options]  Manage custom vocabulary" ;;
  "vocabulary --help") printf '%s\n' "  list" "  set [options]  Replace the vocabulary" ;;
  "vocabulary set --help") echo "  --file <path>" ;;
  "vocabulary set --file {file}") echo "✓ 12 terms saved" ;;
  *) echo "✗ [BAD] $*" >&2; exit 1 ;;
esac
"#,
            file = file.display()
        );
        executable(&plaud, &script);
        assert_eq!(
            CliBackend::new(&plaud).upload_vocabulary(&file).unwrap(),
            VocabularyUpload::Uploaded("✓ 12 terms saved".into())
        );
        assert!(has_command("  set|replace <file>", "set"));
        assert!(!has_command("  settings", "set"));
    }

    #[test]
    fn falls_back_to_the_old_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
case "$*" in
  "files --page 1 --page-size 100") printf '%s
' "ID  Name  Date  Duration" "──" "f_9 Old one 2026-01-02 3m00s" ;;
  *) echo "error: unknown command '$1'" >&2; exit 1 ;;
esac
"#;
        executable(&tmp.path().join("plaud"), script);
        let cli = CliBackend::new(tmp.path().join("plaud"));
        let page = cli.list_page(None, PAGE_SIZE).unwrap();
        assert_eq!(page.entries[0].name, "Old one");
        assert_eq!(page.next, None);
    }

    #[test]
    fn strips_ansi_and_reports_errors() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m\r"), "red");
        let err = error_message("- Fetching file...\n✗ [NOT_FOUND] Nope.\n", "", &["file"]);
        assert_eq!(err, "[NOT_FOUND] Nope.");
    }
}
