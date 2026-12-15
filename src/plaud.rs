//! Access to Plaud recordings through the `plaud` command line tool.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Page size used when listing recordings (the CLI accepts 10..=100).
pub const PAGE_SIZE: u32 = 100;

/// One row of `plaud files`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub id: String,
    /// Possibly truncated by the CLI table; the full name is in [`FileDetails`].
    pub name: String,
    /// `YYYY-MM-DD`.
    pub date: String,
    pub duration: String,
}

/// Output of `plaud file <id>`.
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

/// Everything the UI needs from Plaud. Implemented by [`CliBackend`], and by mocks in tests.
pub trait Backend: Send + Sync + 'static {
    /// One page (1-based) of recordings.
    fn list_page(&self, page: u32, page_size: u32) -> Result<Vec<FileEntry>>;
    fn details(&self, id: &str) -> Result<FileDetails>;
    /// The AI summary, as markdown.
    fn summary(&self, id: &str) -> Result<String>;
    /// The transcript, as text.
    fn transcript(&self, id: &str) -> Result<String>;
    /// Download the audio to `dest_stem` plus an extension chosen by the backend;
    /// returns the written path.
    fn download_audio(&self, id: &str, dest_stem: &Path) -> Result<PathBuf>;
}

/// Runs the `plaud` executable.
pub struct CliBackend {
    program: PathBuf,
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
    fn list_page(&self, page: u32, page_size: u32) -> Result<Vec<FileEntry>> {
        let page = page.to_string();
        let size = page_size.to_string();
        let out = self.run(&["files", "--page", &page, "--page-size", &size])?;
        Ok(parse_files_table(&out))
    }

    fn details(&self, id: &str) -> Result<FileDetails> {
        parse_details(&self.run(&["file", id])?)
    }

    fn summary(&self, id: &str) -> Result<String> {
        self.run_to_string(&["summary", id])
    }

    fn transcript(&self, id: &str) -> Result<String> {
        self.run_to_string(&["transcript", id])
    }

    fn download_audio(&self, id: &str, dest_stem: &Path) -> Result<PathBuf> {
        let url = parse_audio_url(&self.run(&["audio", id])?)?;
        let dest = dest_stem.with_extension(url_extension(&url).unwrap_or("ogg"));
        download_url(&url, &dest)?;
        Ok(dest)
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
    fn strips_ansi_and_reports_errors() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m\r"), "red");
        let err = error_message("- Fetching file...\n✗ [NOT_FOUND] Nope.\n", "", &["file"]);
        assert_eq!(err, "[NOT_FOUND] Nope.");
    }
}
