//! Downloaded notes on disk, organized in subfolders of a root folder.
//!
//! A note is a folder holding a `metadata.json` with the recording id, next to
//! `id.txt` (the id alone), `summary.md`, `transcript.txt` and `audio.<ext>`. Every other folder under the
//! root is a subfolder that can hold notes and further subfolders. Notes are
//! found by their metadata, so they can also be moved around by hand.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::plaud::{ContentKind, Result, sanitize_file_name};

pub const METADATA_FILE: &str = "metadata.json";
/// The recording id alone, for scripts and people. Notes are recognized by their metadata.
pub const ID_FILE: &str = "id.txt";
pub const SUMMARY_FILE: &str = "summary.md";
pub const TRANSCRIPT_FILE: &str = "transcript.txt";
/// The summary as Plaud made it, kept when Claude corrects `summary.md`.
pub const ORIGINAL_SUMMARY_FILE: &str = "summary.original.md";
/// What Claude corrected in the summary.
pub const REVIEW_FILE: &str = "review.md";
/// At the root: what the user taught Claude about the notes (people, spellings, ...),
/// kept up to date by Claude.
pub const KNOWLEDGE_FILE: &str = "CLAUDE.md";
/// The folder at the root where Claude writes the state of the projects, one file per
/// subject. It is not a subfolder for notes.
pub const PROJECTS_DIR: &str = "notes";
/// Audio is saved as `audio.<ext>`, the extension depending on the source.
pub const AUDIO_STEM: &str = "audio";
/// How deep subfolders are looked for.
const MAX_DEPTH: usize = 8;

/// The content of `metadata.json`. Unknown fields (such as Plaud's `duration_ms`) are ignored.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoteMeta {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub created_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub start_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub duration: String,
}

/// A note found in the library.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Note {
    /// The note's own folder, relative to the root.
    pub dir: PathBuf,
    /// What has been saved in it.
    pub saved: BTreeSet<ContentKind>,
}

impl Note {
    /// The subfolder holding the note, relative to the root (empty for the root itself).
    pub fn folder(&self) -> &Path {
        self.dir.parent().unwrap_or(Path::new(""))
    }
}

/// What is under the root folder.
#[derive(Clone, Debug, Default)]
pub struct Library {
    root: PathBuf,
    /// By recording id.
    notes: HashMap<String, Note>,
    /// Subfolders, relative to the root. Always holds the root itself, as the empty path.
    folders: BTreeSet<PathBuf>,
}

impl Library {
    /// Reads the folder tree under `root`. A missing root is an empty library.
    pub fn scan(root: impl Into<PathBuf>) -> Self {
        let mut library = Self {
            root: root.into(),
            ..Self::default()
        };
        library.folders.insert(PathBuf::new());
        library.walk(PathBuf::new(), 0);
        library
    }

    fn walk(&mut self, rel: PathBuf, depth: usize) {
        if depth >= MAX_DEPTH {
            return;
        }
        let Ok(entries) = fs::read_dir(self.root.join(&rel)) else {
            return;
        };
        let mut dirs: Vec<_> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name())
            .filter(|name| !name.to_string_lossy().starts_with('.'))
            .filter(|name| depth > 0 || name != PROJECTS_DIR)
            .collect();
        dirs.sort();
        for name in dirs {
            let child = rel.join(name);
            let abs = self.root.join(&child);
            match read_meta(&abs) {
                Some(meta) => {
                    let saved = saved_kinds(&abs);
                    self.notes.insert(meta.id, Note { dir: child, saved });
                }
                None => {
                    self.folders.insert(child.clone());
                    self.walk(child, depth + 1);
                }
            }
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn note(&self, id: &str) -> Option<&Note> {
        self.notes.get(id)
    }

    pub fn folders(&self) -> &BTreeSet<PathBuf> {
        &self.folders
    }

    /// Number of notes in `folder` and its subfolders.
    pub fn count_in(&self, folder: &Path) -> usize {
        self.notes
            .values()
            .filter(|n| n.folder().starts_with(folder))
            .count()
    }

    /// The folder (relative) where the note `id` lives, or a new, free one in `folder`.
    pub fn note_dir_for(&self, id: &str, name: &str, folder: &Path) -> PathBuf {
        if let Some(note) = self.notes.get(id) {
            return note.dir.clone();
        }
        let base = sanitize_file_name(name);
        let short_id: String = id
            .chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let candidates = std::iter::once(base.clone())
            .chain(std::iter::once(format!("{base} [{short_id}]")))
            .chain((2..).map(|n| format!("{base} [{short_id}] {n}")));
        for candidate in candidates {
            if folder.as_os_str().is_empty() && candidate == PROJECTS_DIR {
                continue;
            }
            let rel = folder.join(candidate);
            let taken_by_note = self
                .notes
                .iter()
                .any(|(other, n)| other != id && n.dir == rel);
            let abs = self.root.join(&rel);
            let taken_on_disk = abs.exists() && read_meta(&abs).is_none_or(|m| m.id != id);
            if !taken_by_note && !taken_on_disk {
                return rel;
            }
        }
        unreachable!("the candidate list is infinite")
    }

    /// Records that `kind` was saved for the note `id` in `dir`.
    pub fn record_saved(&mut self, id: &str, dir: &Path, kind: ContentKind) {
        let note = self.notes.entry(id.to_owned()).or_insert_with(|| Note {
            dir: dir.to_owned(),
            saved: BTreeSet::new(),
        });
        note.saved.insert(kind);
        let mut folder = note.folder().to_owned();
        loop {
            self.folders.insert(folder.clone());
            if !folder.pop() {
                break;
            }
        }
    }

    /// Creates the subfolder `rel` (and its parents).
    pub fn create_folder(&mut self, rel: &Path) -> Result<()> {
        let abs = self.root.join(rel);
        fs::create_dir_all(&abs).map_err(|e| format!("cannot create {}: {e}", abs.display()))?;
        let mut folder = rel.to_owned();
        while !folder.as_os_str().is_empty() {
            self.folders.insert(folder.clone());
            folder.pop();
        }
        Ok(())
    }

    /// Moves the note `id` into the subfolder `to`; returns its new folder (relative).
    pub fn move_note(&mut self, id: &str, to: &Path) -> Result<PathBuf> {
        let src = self
            .notes
            .get(id)
            .ok_or("this recording has no saved note")?
            .dir
            .clone();
        if src.parent().unwrap_or(Path::new("")) == to {
            return Ok(src);
        }
        let name = src.file_name().ok_or("bad note folder")?;
        let dest = to.join(name);
        let abs_dest = self.root.join(&dest);
        if abs_dest.exists() {
            return Err(format!("{} already exists", display_folder(&dest)));
        }
        self.create_folder(to)?;
        let abs_src = self.root.join(&src);
        fs::rename(&abs_src, &abs_dest).map_err(|e| {
            format!(
                "cannot move {} to {}: {e}",
                abs_src.display(),
                abs_dest.display()
            )
        })?;
        let note = self.notes.get_mut(id).expect("checked above");
        note.dir = dest.clone();
        Ok(dest)
    }
}

/// Reads `metadata.json` in `dir`, if it describes a note.
pub fn read_meta(dir: &Path) -> Option<NoteMeta> {
    let text = fs::read_to_string(dir.join(METADATA_FILE)).ok()?;
    let meta: NoteMeta = serde_json::from_str(&text).ok()?;
    (!meta.id.is_empty()).then_some(meta)
}

/// Writes `metadata.json` in `dir`, unless one is already there.
pub fn write_meta_if_missing(dir: &Path, meta: &NoteMeta) -> Result<()> {
    if dir.join(METADATA_FILE).exists() {
        return Ok(());
    }
    write_meta(dir, meta)
}

/// Writes `metadata.json` in `dir`, over the one there.
pub fn write_meta(dir: &Path, meta: &NoteMeta) -> Result<()> {
    let path = dir.join(METADATA_FILE);
    let json = serde_json::to_string_pretty(meta).map_err(|e| e.to_string())?;
    fs::write(&path, json + "\n").map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Writes `id.txt` in `dir`, unless one is already there.
pub fn write_id_if_missing(dir: &Path, id: &str) -> Result<()> {
    let path = dir.join(ID_FILE);
    if path.exists() {
        return Ok(());
    }
    fs::write(&path, format!("{id}\n")).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn saved_kinds(dir: &Path) -> BTreeSet<ContentKind> {
    let mut saved = BTreeSet::new();
    if dir.join(SUMMARY_FILE).is_file() {
        saved.insert(ContentKind::Summary);
    }
    if dir.join(TRANSCRIPT_FILE).is_file() {
        saved.insert(ContentKind::Transcript);
    }
    let has_audio = fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        let path = e.path();
        path.file_stem().is_some_and(|s| s == AUDIO_STEM)
            && path.extension().is_some_and(|ext| ext != "part")
            && path.is_file()
    });
    if has_audio {
        saved.insert(ContentKind::Audio);
    }
    saved
}

/// Turns what the user typed (`Projects/Tweezer`) into a safe relative folder path.
pub fn parse_folder(input: &str) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for part in input.split(['/', '\\']).map(str::trim) {
        match part {
            "" | "." => {}
            ".." => return Err("“..” is not allowed in a folder name".to_owned()),
            part => path.push(sanitize_file_name(part)),
        }
    }
    Ok(path)
}

/// `Projects/Tweezer` → `/Projects/Tweezer`; the root is `/`.
pub fn display_folder(rel: &Path) -> String {
    let parts: Vec<_> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect();
    format!("/{}", parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(root: &Path, rel: &str, id: &str, files: &[&str]) {
        let dir = root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        let meta = NoteMeta {
            id: id.into(),
            name: rel.into(),
            ..NoteMeta::default()
        };
        write_meta_if_missing(&dir, &meta).unwrap();
        for f in files {
            fs::write(dir.join(f), "x").unwrap();
        }
    }

    #[test]
    fn scans_notes_and_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        note(root, "Meeting A", "f_a", &["summary.md"]);
        note(
            root,
            "Projects/Tweezer/Meeting B",
            "f_b",
            &["audio.ogg", "transcript.txt"],
        );
        fs::create_dir_all(root.join("Empty")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        // Claude's project files: not a subfolder at the root, an ordinary one below.
        fs::create_dir_all(root.join("notes")).unwrap();
        fs::create_dir_all(root.join("Empty/notes")).unwrap();
        // A Plaud-style metadata file, with fields we don't know.
        fs::create_dir_all(root.join("Old")).unwrap();
        fs::write(
            root.join("Old/metadata.json"),
            r#"{"id": "f_c", "name": "Old", "duration_ms": 3479780, "is_team_file": false}"#,
        )
        .unwrap();

        let lib = Library::scan(root);
        let folders: Vec<String> = lib.folders().iter().map(|f| display_folder(f)).collect();
        assert_eq!(
            folders,
            [
                "/",
                "/Empty",
                "/Empty/notes",
                "/Projects",
                "/Projects/Tweezer"
            ]
        );
        assert_eq!(
            lib.note_dir_for("f_n", "notes", Path::new("")),
            Path::new("notes [f_n]")
        );
        assert_eq!(lib.note("f_a").unwrap().folder(), Path::new(""));
        let b = lib.note("f_b").unwrap();
        assert_eq!(b.folder(), Path::new("Projects/Tweezer"));
        assert_eq!(
            b.saved,
            BTreeSet::from([ContentKind::Audio, ContentKind::Transcript])
        );
        assert!(lib.note("f_c").is_some());
        assert_eq!(lib.count_in(Path::new("Projects")), 1);
        assert_eq!(lib.count_in(Path::new("")), 3);
    }

    #[test]
    fn missing_root_is_empty() {
        let lib = Library::scan("/nonexistent/plinx/root");
        assert!(lib.note("f_a").is_none());
        assert_eq!(lib.folders().len(), 1);
    }

    #[test]
    fn picks_free_note_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        note(root, "Work/Daily", "f_other1234", &[]);
        let lib = Library::scan(root);
        // Same name as another recording: the short id disambiguates.
        assert_eq!(
            lib.note_dir_for("f_new567890", "Daily", Path::new("Work")),
            Path::new("Work/Daily [567890]")
        );
        assert_eq!(
            lib.note_dir_for("f_new567890", "Daily", Path::new("")),
            Path::new("Daily")
        );
        // A recording that already has a note keeps its folder.
        assert_eq!(
            lib.note_dir_for("f_other1234", "Renamed", Path::new("Elsewhere")),
            Path::new("Work/Daily")
        );
    }

    #[test]
    fn moves_notes_between_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        note(root, "Inbox/Meeting", "f_a", &["summary.md"]);
        note(root, "Archive/Meeting", "f_b", &[]);
        let mut lib = Library::scan(root);

        let dest = lib.move_note("f_a", Path::new("Projects/X")).unwrap();
        assert_eq!(dest, Path::new("Projects/X/Meeting"));
        assert!(root.join("Projects/X/Meeting/summary.md").is_file());
        assert!(!root.join("Inbox/Meeting").exists());
        assert!(lib.folders().contains(Path::new("Projects")));
        assert_eq!(Library::scan(root).note("f_a").unwrap().dir, dest);

        let err = lib.move_note("f_a", Path::new("Archive")).unwrap_err();
        assert!(err.contains("/Archive/Meeting already exists"), "{err}");
        assert!(lib.move_note("f_zzz", Path::new("")).is_err());
    }

    #[test]
    fn parses_folder_input() {
        assert_eq!(
            parse_folder(" Projects / Tweezer/ ").unwrap(),
            Path::new("Projects/Tweezer")
        );
        assert_eq!(parse_folder("/").unwrap(), Path::new(""));
        assert_eq!(parse_folder("a:b").unwrap(), Path::new("a_b"));
        assert!(parse_folder("a/../b").is_err());
        assert_eq!(display_folder(Path::new("")), "/");
        assert_eq!(display_folder(Path::new("a/b")), "/a/b");
    }
}
