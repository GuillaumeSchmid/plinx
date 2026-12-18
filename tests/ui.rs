//! UI tests driven by egui_kittest, against an in-memory Plaud backend.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::accesskit::{Role, Toggled};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use plinx::PlinxApp;
use plinx::acp::{Assistant, Event, Sandbox, Session, SessionConfig};
use plinx::app::{Entry, Loadable};
use plinx::plaud::{Backend, ContentKind, FileDetails, FileEntry, Page, Result, VocabularyUpload};
use tempfile::TempDir;

struct Recording {
    id: &'static str,
    name: &'static str,
    start_at: &'static str,
    summary: Option<&'static str>,
}

#[derive(Default)]
struct MockBackend {
    recordings: Vec<Recording>,
    list_error: Option<String>,
    calls: Mutex<Vec<String>>,
    /// Audio downloads so far; the first `audio_failures` of them fail.
    audio_calls: Arc<AtomicU32>,
    audio_failures: u32,
    /// Whether vocabulary can be uploaded, and the vocabularies uploaded.
    takes_vocabulary: bool,
    vocabularies: Arc<Mutex<Vec<String>>>,
}

impl MockBackend {
    fn sample() -> Self {
        // Deliberately not in chronological order.
        Self {
            recordings: vec![
                Recording {
                    id: "f_b",
                    name: "Middle meeting",
                    start_at: "2026-12-01T09:00:00.000Z",
                    summary: None,
                },
                Recording {
                    id: "f_c",
                    name: "Newest meeting",
                    start_at: "2026-12-10T13:06:22.000Z",
                    summary: Some("# Meeting summary\n\nWe decided to ship **on Friday**.\n"),
                },
                Recording {
                    id: "f_a",
                    name: "Oldest meeting",
                    start_at: "2026-11-10T08:30:00.000Z",
                    summary: Some("# Old summary\n"),
                },
            ],
            ..Default::default()
        }
    }

    fn find(&self, id: &str) -> Result<&Recording> {
        self.recordings
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| format!("[NOT_FOUND] {id}"))
    }
}

impl Backend for MockBackend {
    fn list_page(&self, cursor: Option<&str>, page_size: u32) -> Result<Page> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("files {}", cursor.unwrap_or("-")));
        if let Some(e) = &self.list_error {
            return Err(e.clone());
        }
        // The cursor is the number of recordings listed so far.
        let skip: usize = cursor.map_or(0, |c| c.parse().unwrap());
        let entries: Vec<FileEntry> = self
            .recordings
            .iter()
            .skip(skip)
            .take(page_size as usize)
            .map(|r| FileEntry {
                id: r.id.into(),
                name: r.name.chars().take(10).collect(), // listings may truncate names
                date: r.start_at[..10].into(),
                duration: "10m00s".into(),
            })
            .collect();
        let listed = skip + entries.len();
        let next = (listed < self.recordings.len()).then(|| listed.to_string());
        Ok(Page { entries, next })
    }

    fn details(&self, id: &str) -> Result<FileDetails> {
        let r = self.find(id)?;
        Ok(FileDetails {
            id: r.id.into(),
            name: r.name.into(),
            created_at: r.start_at.into(),
            start_at: r.start_at.into(),
            duration: "57m59s".into(),
            serial_number: "-".into(),
            audio: true,
            transcript: true,
            summary: r.summary.is_some(),
        })
    }

    fn summary(&self, id: &str) -> Result<String> {
        self.find(id)?
            .summary
            .map(str::to_owned)
            .ok_or_else(|| "no summary".into())
    }

    fn transcript(&self, id: &str) -> Result<String> {
        Ok(format!("[00:01 - 00:05] Speaker 1: hello from {id}"))
    }

    fn download_audio(&self, id: &str, dest_stem: &Path) -> Result<PathBuf> {
        if self.audio_calls.fetch_add(1, Ordering::SeqCst) < self.audio_failures {
            return Err("connection reset".into());
        }
        let path = dest_stem.with_extension("ogg");
        std::fs::write(&path, format!("audio of {id}")).map_err(|e| e.to_string())?;
        Ok(path)
    }

    fn upload_vocabulary(&self, file: &Path) -> Result<VocabularyUpload> {
        self.vocabulary_upload(file)
    }
}

impl MockBackend {
    fn vocabulary_upload(&self, file: &Path) -> Result<VocabularyUpload> {
        if !self.takes_vocabulary {
            return Ok(VocabularyUpload::Unsupported("not with this mock".into()));
        }
        let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
        self.vocabularies.lock().unwrap().push(text);
        Ok(VocabularyUpload::Uploaded("saved".into()))
    }
}

fn harness_with(app: PlinxApp) -> Harness<'static, PlinxApp> {
    let mut harness = Harness::builder()
        .with_size([1400.0, 800.0])
        .build_ui_state(|ui, app: &mut PlinxApp| app.ui(ui), app);
    harness.run();
    harness
}

/// An app whose notes root is a fresh temporary folder.
fn harness(backend: MockBackend) -> (Harness<'static, PlinxApp>, TempDir) {
    let root = tempfile::tempdir().unwrap();
    let harness = harness_with(PlinxApp::new_inline(backend).with_notes_root(root.path()));
    (harness, root)
}

/// Puts a note for recording `id` in `root/rel`, like a previous download would.
fn existing_note(root: &Path, rel: &str, id: &str) {
    let dir = root.join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    let meta = format!(r#"{{"id": "{id}", "name": "x"}}"#);
    std::fs::write(dir.join("metadata.json"), meta).unwrap();
    std::fs::write(dir.join("summary.md"), "# Saved earlier\n").unwrap();
}

#[test]
fn lists_recordings_most_recent_first_with_details() {
    let (harness, _root) = harness(MockBackend::sample());

    let ids: Vec<&str> = harness
        .state()
        .files()
        .iter()
        .map(|r| r.entry.id.as_str())
        .collect();
    assert_eq!(ids, ["f_c", "f_b", "f_a"]);

    // Full names come from the details, not from the truncated listing.
    let newest = harness.get_by_label("Newest meeting").rect();
    let middle = harness.get_by_label("Middle meeting").rect();
    let oldest = harness.get_by_label("Oldest meeting").rect();
    assert!(newest.top() < middle.top() && middle.top() < oldest.top());

    harness.get_by_label_contains("2026-12-10 13:06 UTC · 57m59s · has audio, summary, transcript");
    harness.get_by_label_contains(
        "2026-12-01 09:00 UTC · 57m59s · has audio, transcript · no summary",
    );
    harness.get_by_label("3 recordings");
}

#[test]
fn selecting_a_recording_shows_details_and_markdown_summary() {
    let (mut harness, _root) = harness(MockBackend::sample());
    harness.get_by_label("Select a recording on the left.");

    harness.get_by_label("Newest meeting").click();
    harness.run();

    harness.get_by_label("f_c");
    assert_eq!(harness.get_all_by_label("2026-12-10 13:06 UTC").count(), 2); // created + started
    // Rendered by the markdown widget: the heading is its own text, without `#`.
    harness.get_by_label("Meeting summary");
    assert!(harness.query_by_label_contains("# Meeting").is_none());

    harness
        .get_by_role_and_label(Role::Button, "Transcript")
        .click(); // the tab, not the grid key
    harness.run();
    harness.get_by_label("[00:01 - 00:05] Speaker 1: hello from f_c");
}

#[test]
fn missing_summary_cannot_be_downloaded() {
    let (mut harness, _root) = harness(MockBackend::sample());
    harness.get_by_label("Middle meeting").click();
    harness.run();

    harness.get_by_label("No summary for this recording.");
    assert!(
        harness
            .get_by_label("Download summary")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        !harness
            .get_by_label("Download transcript")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn downloads_all_three_for_selected_recordings() {
    let (mut harness, dir) = harness(MockBackend::sample());

    // Nothing selected yet: the batch buttons are disabled.
    assert!(harness.get_by_label("All 3").accesskit_node().is_disabled());

    // Row checkboxes come after "Select all", in list order: newest, middle, oldest.
    let boxes: Vec<_> = harness.get_all_by_role(Role::CheckBox).collect();
    assert_eq!(boxes.len(), 4);
    boxes[1].click();
    boxes[3].click();
    harness.run();
    harness.get_by_label("2 selected, download:");

    harness.get_by_label("All 3").click();
    harness.run();

    let newest = dir.path().join("Newest meeting");
    let oldest = dir.path().join("Oldest meeting");
    assert_eq!(
        std::fs::read_to_string(newest.join("audio.ogg")).unwrap(),
        "audio of f_c"
    );
    assert!(
        std::fs::read_to_string(newest.join("summary.md"))
            .unwrap()
            .contains("**on Friday**")
    );
    assert!(
        std::fs::read_to_string(oldest.join("transcript.txt"))
            .unwrap()
            .contains("f_a")
    );
    assert!(!dir.path().join("Middle meeting").exists());
    harness.get_by_label("6 saved");

    let state = harness.state();
    assert!(matches!(
        state.download_state("f_a", ContentKind::Summary),
        Some(Loadable::Ready(_))
    ));
}

#[test]
fn select_all_then_partial_download_reports_missing_summary() {
    let (mut harness, dir) = harness(MockBackend::sample());

    harness.get_by_label("Select all").click();
    harness.run();
    assert_eq!(
        harness
            .get_by_label("Select all")
            .accesskit_node()
            .toggled(),
        Some(Toggled::True)
    );
    harness.get_by_label("3 selected, download:");

    harness.get_by_label("Summaries").click();
    harness.run();
    harness.get_by_label("2 saved");
    harness.get_by_label("1 failed");
    assert!(dir.path().join("Newest meeting/summary.md").exists());
    assert!(!dir.path().join("Newest meeting/audio.ogg").exists());
}

#[test]
fn listing_is_paginated() {
    let names: Vec<&'static str> = (0..150)
        .map(|i| &*Box::leak(format!("Recording {i:03}").into_boxed_str()))
        .collect();
    let starts: Vec<&'static str> = (0..150)
        .map(|i| {
            &*Box::leak(
                format!("2026-{:02}-{:02}T10:00:00.000Z", 1 + i / 28, 1 + i % 28).into_boxed_str(),
            )
        })
        .collect();
    let ids: Vec<&'static str> = (0..150)
        .map(|i| &*Box::leak(format!("f_{i:03}").into_boxed_str()))
        .collect();
    let backend = MockBackend {
        recordings: (0..150)
            .map(|i| Recording {
                id: ids[i],
                name: names[i],
                start_at: starts[i],
                summary: None,
            })
            .collect(),
        ..Default::default()
    };
    let (harness, _root) = harness(backend);
    let files = harness.state().files();
    assert_eq!(files.len(), 150);
    assert_eq!(files[0].entry.id, "f_149");
    assert_eq!(files[149].entry.id, "f_000");
    harness.get_by_label("150 recordings");
}

#[test]
fn listing_error_is_shown() {
    let backend = MockBackend {
        list_error: Some("[UNAUTHORIZED] run `plaud login`".into()),
        ..Default::default()
    };
    let (harness, _root) = harness(backend);
    harness.get_by_label("Listing failed: [UNAUTHORIZED] run `plaud login`");
}

#[test]
fn downloads_into_a_new_subfolder() {
    let (mut harness, root) = harness(MockBackend::sample());
    harness.get_by_label("New subfolder:").focus();
    harness.run();
    harness
        .get_by_label("New subfolder:")
        .type_text("Projects/Tweezer");
    harness.run();
    harness.get_by_label("Create").click();
    harness.run();
    assert!(root.path().join("Projects/Tweezer").is_dir());
    harness.get_by_label("Created /Projects/Tweezer");
    assert_eq!(
        harness.state().target_folder(),
        Path::new("Projects/Tweezer")
    );

    harness.get_by_label("Newest meeting").click();
    harness.run();
    harness.get_by_label("Not saved yet; downloads go to /Projects/Tweezer");
    harness.get_by_label("Download all 3").click();
    harness.run();

    let note = root.path().join("Projects/Tweezer/Newest meeting");
    for file in ["audio.ogg", "summary.md", "transcript.txt"] {
        assert!(note.join(file).is_file(), "{file}");
    }
    let meta = std::fs::read_to_string(note.join("metadata.json")).unwrap();
    assert!(
        meta.contains(r#""id": "f_c""#) && meta.contains("2026-12-10T13:06:22.000Z"),
        "{meta}"
    );
    harness.get_by_label("Note saved in /Projects/Tweezer (audio, summary, transcript)");
    harness.get_by_label_contains("· saved in /Projects/Tweezer");
}

#[test]
fn finds_existing_notes_and_filters_by_folder() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Archive/2026/Old", "f_a");
    std::fs::create_dir_all(root.path().join("Projects")).unwrap();
    let mut harness =
        harness_with(PlinxApp::new_inline(MockBackend::sample()).with_notes_root(root.path()));

    harness.get_by_label_contains("· saved in /Archive/2026");

    let pick = |harness: &mut Harness<'static, PlinxApp>, option: &str| {
        harness.get_by_label("Show:").click();
        harness.run();
        harness.get_by_label(option).click();
        harness.run();
    };
    pick(&mut harness, "Saved in /Archive");
    assert!(harness.query_by_label("Oldest meeting").is_some());
    assert!(harness.query_by_label("Newest meeting").is_none());

    pick(&mut harness, "Saved in /Projects");
    harness.get_by_label("No recordings match.");

    pick(&mut harness, "Not saved");
    assert!(harness.query_by_label("Oldest meeting").is_none());
    assert!(harness.query_by_label("Newest meeting").is_some());
    assert!(harness.query_by_label("Middle meeting").is_some());

    // "Select all" only selects what is shown.
    harness.get_by_label("Select all").click();
    harness.run();
    harness.get_by_label("2 selected, download:");
}

#[test]
fn existing_note_is_reused_and_can_be_moved() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Inbox/Old", "f_a");
    std::fs::create_dir_all(root.path().join("Archive")).unwrap();
    let mut harness =
        harness_with(PlinxApp::new_inline(MockBackend::sample()).with_notes_root(root.path()));

    harness.get_by_label("Oldest meeting").click();
    harness.run();
    harness.get_by_label("Note saved in /Inbox (summary)");

    // Downloads go to the note's existing folder, whatever the target folder.
    harness.get_by_label("Download transcript").click();
    harness.run();
    assert!(root.path().join("Inbox/Old/transcript.txt").is_file());
    harness.get_by_label("Note saved in /Inbox (summary, transcript)");

    // Choose /Archive as the target folder, then move the note there.
    harness.get_by_label("Save new notes in:").click();
    harness.run();
    harness.get_by_label("/Archive (0)").click();
    harness.run();
    harness.get_by_label("Move note to /Archive").click();
    harness.run();

    assert!(root.path().join("Archive/Old/summary.md").is_file());
    assert!(!root.path().join("Inbox/Old").exists());
    harness.get_by_label("Moved 1 note(s) to /Archive");
    harness.get_by_label("Note saved in /Archive (summary, transcript)");
    assert!(harness.query_by_label("Move note to /Archive").is_none());
}

#[test]
fn batch_move_of_selected_notes() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Old", "f_a");
    existing_note(root.path(), "Mid", "f_b");
    let mut app = PlinxApp::new_inline(MockBackend::sample()).with_notes_root(root.path());
    app.create_folder("Done");
    let mut harness = harness_with(app);

    harness.get_by_label("Select all").click();
    harness.run();
    harness.get_by_label("Move to /Done").click();
    harness.run();
    // f_c has no note: it is skipped, not an error.
    harness.get_by_label("Moved 2 note(s) to /Done");
    assert!(root.path().join("Done/Old").is_dir() && root.path().join("Done/Mid").is_dir());
}

/// Writes a config file whose notes root is `notes`, so tests never see the user's own.
fn write_config(path: &Path, notes: &Path, download_all_at_start: bool) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let config = serde_json::json!({
        "notes_root": notes,
        "download_all_at_start": download_all_at_start,
    });
    std::fs::write(path, config.to_string()).unwrap();
}

/// Opens File > Parameters….
fn open_parameters(harness: &mut Harness<'static, PlinxApp>) {
    harness.get_by_label("File").click();
    harness.run();
    harness
        .get_by(|n| {
            n.role() == Role::Button && n.label().is_some_and(|l| l.contains("Parameters…"))
        })
        .click();
    harness.run();
    harness.get_by_label("Parameters");
}

/// Replaces the text of the parameters field labelled `label`.
fn set_field(harness: &mut Harness<'static, PlinxApp>, label: &str, text: &str) {
    harness.get_by_label(label).focus();
    harness.run();
    harness.key_combination_modifiers(egui::Modifiers::COMMAND, &[egui::Key::A]);
    harness.run();
    harness.key_press(egui::Key::Delete);
    harness.run();
    harness.get_by_label(label).type_text(text);
    harness.run();
}

#[test]
fn notes_folder_is_set_in_parameters_and_saved() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config/plinx.json");
    let notes = tmp.path().join("my notes");
    existing_note(&notes, "Team/Note", "f_b");
    write_config(&config, &tmp.path().join("first notes"), false);

    let app = PlinxApp::new_inline(MockBackend::sample()).with_config_file(config.clone());
    let mut harness = harness_with(app);
    open_parameters(&mut harness);
    set_field(&mut harness, "Notes folder:", &notes.display().to_string());
    harness.get_by_label("OK").click();
    harness.run();
    assert!(harness.query_by_label("Parameters").is_none());
    harness.get_by_label_contains("· saved in /Team");
    assert_eq!(harness.state().library().root(), notes);

    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("my notes"), "{saved}");
    let reloaded = PlinxApp::new_inline(MockBackend::sample()).with_config_file(config);
    assert_eq!(reloaded.library().root(), notes);
    assert!(reloaded.library().note("f_b").is_some());
}

#[test]
fn cancel_discards_parameters() {
    let (mut harness, root) = harness(MockBackend::sample());
    open_parameters(&mut harness);
    set_field(&mut harness, "Notes folder:", "/somewhere/else");
    set_field(&mut harness, "Plaud executable:", "/opt/plaud");
    harness.get_by_label("Cancel").click();
    harness.run();
    assert!(harness.query_by_label("Parameters").is_none());
    assert_eq!(harness.state().library().root(), root.path());
    assert_eq!(harness.state().plaud_bin(), Path::new(""));

    // Reopening shows the current settings again.
    open_parameters(&mut harness);
    let root_text = root.path().display().to_string();
    assert_eq!(
        harness
            .get_by_label("Notes folder:")
            .accesskit_node()
            .value()
            .as_deref(),
        Some(root_text.as_str())
    );
}

#[test]
fn plaud_executable_is_set_in_parameters_and_used() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("plinx.json");
    let program = tmp.path().join("bin/plaud");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::write(&program, "#!/bin/sh\n").unwrap();

    // The factory gives the "new" executable one extra recording, to see it is used.
    let made: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let factory = {
        let made = Arc::clone(&made);
        move |program: &Path| {
            made.lock().unwrap().push(program.to_owned());
            let mut backend = MockBackend::sample();
            backend.recordings.push(Recording {
                id: "f_new",
                name: "From the other plaud",
                start_at: "2026-12-12T10:00:00.000Z",
                summary: None,
            });
            backend
        }
    };
    write_config(&config, &tmp.path().join("notes"), false);
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_config_file(config.clone())
        .with_backend_factory(factory.clone());
    let mut harness = harness_with(app);
    assert!(
        made.lock().unwrap().is_empty(),
        "nothing set: the given backend is kept"
    );
    harness.get_by_label("3 recordings");

    // A path that leads nowhere is refused.
    open_parameters(&mut harness);
    set_field(&mut harness, "Plaud executable:", "/no/such/plaud");
    harness.get_by_label("OK").click();
    harness.run();
    harness.get_by_label("/no/such/plaud is not a file");
    assert!(made.lock().unwrap().is_empty());

    set_field(
        &mut harness,
        "Plaud executable:",
        &program.display().to_string(),
    );
    harness.get_by_label("OK").click();
    harness.run();
    assert!(harness.query_by_label("Parameters").is_none());
    assert_eq!(*made.lock().unwrap(), std::slice::from_ref(&program));
    harness.get_by_label("From the other plaud");
    harness.get_by_label("4 recordings");

    // Saved, and used again at the next start.
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("bin/plaud"), "{saved}");
    made.lock().unwrap().clear();
    let _reloaded = PlinxApp::new_inline(MockBackend::sample())
        .with_config_file(config)
        .with_backend_factory(factory);
    assert_eq!(*made.lock().unwrap(), [program]);
}

#[test]
fn downloads_everything_missing_at_startup() {
    let root = tempfile::tempdir().unwrap();
    // f_a already has a note with its summary, but no id file yet.
    existing_note(root.path(), "Archive/Old", "f_a");
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_notes_root(root.path())
        .with_download_all_at_start(true);
    let harness = harness_with(app);

    // f_b has no summary: audio and transcript only. f_a only lacked audio and transcript.
    harness.get_by_label("7 saved");
    harness.get_by_label_contains("Downloading 7 missing file(s) into");
    let newest = root.path().join("Newest meeting");
    let middle = root.path().join("Middle meeting");
    let old = root.path().join("Archive/Old");
    for file in ["audio.ogg", "summary.md", "transcript.txt", "metadata.json"] {
        assert!(newest.join(file).is_file(), "{file}");
    }
    assert!(middle.join("audio.ogg").is_file() && !middle.join("summary.md").exists());
    assert!(old.join("audio.ogg").is_file() && old.join("transcript.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(old.join("summary.md")).unwrap(),
        "# Saved earlier\n"
    );
    for (dir, id) in [(&newest, "f_c"), (&middle, "f_b"), (&old, "f_a")] {
        assert_eq!(
            std::fs::read_to_string(dir.join("id.txt")).unwrap(),
            format!("{id}\n")
        );
    }
}

#[test]
fn downloaded_recordings_are_indexed_and_not_downloaded_again() {
    let root = tempfile::tempdir().unwrap();
    let idx = root.path().join("idx");
    existing_note(root.path(), "Archive/Old", "f_a");
    let start = |backend: MockBackend| {
        harness_with(
            PlinxApp::new_inline(backend)
                .with_notes_root(root.path())
                .with_download_all_at_start(true),
        )
    };
    let harness = start(MockBackend::sample());
    harness.get_by_label("7 saved");
    assert_eq!(
        std::fs::read_to_string(&idx).unwrap(),
        "f_a\tArchive/Old\nf_b\tMiddle meeting\nf_c\tNewest meeting\n"
    );
    drop(harness);

    // Notes deleted or incomplete since: what is listed is not downloaded again.
    std::fs::remove_dir_all(root.path().join("Newest meeting")).unwrap();
    std::fs::remove_file(root.path().join("Middle meeting/audio.ogg")).unwrap();
    let backend = MockBackend::sample();
    let audio_calls = Arc::clone(&backend.audio_calls);
    let mut harness = start(backend);
    harness.get_by_label("All recordings are saved (3 already downloaded, listed in idx)");
    assert!(!root.path().join("Newest meeting").exists());
    assert_eq!(audio_calls.load(Ordering::SeqCst), 0);

    // Downloading it by hand still works, and the index follows a move.
    harness.get_by_label("Middle meeting").click();
    harness.run();
    harness.get_by_label_contains("Download again").click();
    harness.run();
    assert!(root.path().join("Middle meeting/audio.ogg").is_file());
    std::fs::create_dir(root.path().join("Done")).unwrap();
    std::fs::rename(
        root.path().join("Middle meeting"),
        root.path().join("Done/Middle meeting"),
    )
    .unwrap();
    drop(harness);
    start(MockBackend::sample());
    assert_eq!(
        std::fs::read_to_string(&idx).unwrap(),
        "f_a\tArchive/Old\nf_b\tDone/Middle meeting\nf_c\tNewest meeting\n"
    );
}

#[test]
fn failed_downloads_are_tried_again_after_a_wait() {
    let root = tempfile::tempdir().unwrap();
    let backend = MockBackend {
        audio_failures: 2,
        ..MockBackend::sample()
    };
    let audio_calls = Arc::clone(&backend.audio_calls);
    let app = PlinxApp::new_inline(backend)
        .with_notes_root(root.path())
        .with_retry_delay(Duration::from_millis(50))
        .with_download_all_at_start(true);
    let started = Instant::now();
    let harness = harness_with(app);
    // The first audio failed twice, then came on the third try.
    assert!(started.elapsed() >= Duration::from_millis(100));
    harness.get_by_label("8 saved");
    assert_eq!(audio_calls.load(Ordering::SeqCst), 5);
    assert_eq!(
        std::fs::read_to_string(root.path().join("idx"))
            .unwrap()
            .lines()
            .count(),
        3
    );

    // Three failures: the download fails, and the recording is not listed.
    let root = tempfile::tempdir().unwrap();
    let backend = MockBackend {
        audio_failures: 3,
        ..MockBackend::sample()
    };
    let audio_calls = Arc::clone(&backend.audio_calls);
    let app = PlinxApp::new_inline(backend)
        .with_notes_root(root.path())
        .with_retry_delay(Duration::ZERO)
        .with_download_all_at_start(true);
    let harness = harness_with(app);
    harness.get_by_label("7 saved");
    assert_eq!(audio_calls.load(Ordering::SeqCst), 5);
    let idx = std::fs::read_to_string(root.path().join("idx")).unwrap();
    assert_eq!(idx.lines().count(), 2, "{idx}");
    assert!(!root.path().join("Newest meeting/audio.ogg").exists());
    assert!(!idx.contains("f_c"), "{idx}");
}

#[test]
fn startup_download_waits_for_an_existing_notes_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("not yet");
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_notes_root(&missing)
        .with_download_all_at_start(true);
    let mut harness = harness_with(app);
    harness.get_by_label_contains("Not downloading all recordings:");
    assert!(!missing.exists());

    let notes = tmp.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    open_parameters(&mut harness);
    set_field(&mut harness, "Notes folder:", &notes.display().to_string());
    harness.get_by_label("OK").click();
    harness.run();
    harness.get_by_label("8 saved");
    assert!(notes.join("Newest meeting/id.txt").is_file());
}

#[test]
fn startup_download_can_be_turned_off() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("plinx.json");
    let notes = tmp.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    write_config(&config, &notes, true);

    let mut harness =
        harness_with(PlinxApp::new_inline(MockBackend::sample()).with_config_file(config.clone()));
    harness.get_by_label("8 saved");

    open_parameters(&mut harness);
    harness
        .get_by_label("Download all recordings at startup")
        .click();
    harness.run();
    harness.get_by_label("OK").click();
    harness.run();
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(saved["download_all_at_start"], false);

    std::fs::remove_dir_all(notes.join("Newest meeting")).unwrap();
    let harness =
        harness_with(PlinxApp::new_inline(MockBackend::sample()).with_config_file(config));
    assert!(harness.query_by_label_contains("missing file(s)").is_none());
    assert!(!notes.join("Newest meeting").exists());
}

/// One message to the mock Claude.
struct Turn<'a> {
    /// 1 for the first message of a session.
    number: usize,
    prompt: &'a str,
    sandbox: &'a Sandbox,
}

/// Claude, as a script.
type Script = dyn Fn(&Turn, &mut dyn FnMut(Event)) -> Result<String> + Send + Sync;

struct MockAssistant(Arc<Script>);

impl MockAssistant {
    fn new(
        script: impl Fn(&Turn, &mut dyn FnMut(Event)) -> Result<String> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(script))
    }
}

impl Assistant for MockAssistant {
    fn start(
        &self,
        config: SessionConfig,
        _on_event: &mut dyn FnMut(Event),
    ) -> Result<Box<dyn Session>> {
        Ok(Box::new(MockSession {
            script: Arc::clone(&self.0),
            sandbox: config.sandbox,
            turns: 0,
        }))
    }
}

struct MockSession {
    script: Arc<Script>,
    sandbox: Sandbox,
    turns: usize,
}

impl Session for MockSession {
    fn prompt(
        &mut self,
        prompt: &str,
        _cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event),
    ) -> Result<String> {
        self.turns += 1;
        let turn = Turn {
            number: self.turns,
            prompt,
            sandbox: &self.sandbox,
        };
        (self.script)(&turn, on_event)
    }
}

fn open_claude_menu(harness: &mut Harness<'static, PlinxApp>) {
    harness
        .get_by_role_and_label(Role::Button, "Claude")
        .click();
    harness.run();
}

#[test]
fn claude_corrects_a_summary() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Inbox/Old", "f_a");
    existing_note(root.path(), "Inbox/Other", "f_x");
    let base = root.path().canonicalize().unwrap();
    let claude = MockAssistant::new(move |task, on_event| {
        let summary = base.join("Inbox/Old/summary.md");
        assert!(
            task.prompt.contains(&summary.display().to_string()),
            "{}",
            task.prompt
        );
        assert!(task.prompt.contains("Oldest meeting"));
        assert!(task.sandbox.can_write(&summary));
        assert!(
            !task
                .sandbox
                .can_write(&base.join("Inbox/Old/transcript.txt"))
        );
        assert!(!task.sandbox.can_write(&base.join("Inbox/Other/summary.md")));
        assert!(task.sandbox.can_read(&base.join("Inbox/Other/summary.md")));
        on_event(Event::Info("Connected to fake".into()));
        on_event(Event::Tool {
            id: "t1".into(),
            title: "Edit summary.md".into(),
            kind: "edit".into(),
            status: "pending".into(),
        });
        std::fs::write(&summary, "# Saved later\n").unwrap();
        on_event(Event::Wrote(summary));
        on_event(Event::Tool {
            id: "t1".into(),
            title: "Edit summary.md".into(),
            kind: "edit".into(),
            status: "completed".into(),
        });
        on_event(Event::Text("Fixed the ".into()));
        on_event(Event::Text("title.".into()));
        Ok("Fixed the title.".into())
    });
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_notes_root(root.path())
        .with_assistant(claude);
    let mut harness = harness_with(app);

    harness.get_by_label("Oldest meeting").click();
    harness.run();
    harness.get_by_label("Saved earlier"); // the note's own summary, not Plaud's
    harness.get_by_label("Check summary with Claude").click();
    harness.run();

    let note = root.path().join("Inbox/Old");
    let read = |f: &str| std::fs::read_to_string(note.join(f)).unwrap();
    assert_eq!(read("summary.md"), "# Saved later\n");
    assert_eq!(read("summary.original.md"), "# Saved earlier\n");
    assert_eq!(read("review.md"), "Fixed the title.\n");
    harness.get_by_label("Saved later");
    harness.get_by_label("Claude checked the summary of “Oldest meeting”");

    // The conversation panel opened, with the whole exchange.
    harness.get_by_label("Check the summary of “Oldest meeting”");
    harness.get_by_label_contains("Check the summary of the recording “Oldest meeting”");
    harness.get_by_label("Connected to fake");
    harness.get_by_label("edit: Edit summary.md (completed)");
    harness.get_by_label("wrote Inbox/Old/summary.md");
    harness.get_by_label("Fixed the title.");
    harness.get_by_label("Done.");
    let conversation = harness.state().conversation();
    assert_eq!(conversation.len(), 6, "{conversation:#?}");
    assert!(!harness.state().agent_busy());

    // Not downloaded again while the conversation about it is open.
    harness.get_by_label_contains("Download again").click();
    harness.run();
    harness.get_by_label("Claude is checking this recording (end the conversation first)");
    assert_eq!(read("summary.original.md"), "# Saved earlier\n");

    // Then, downloading it again keeps Claude's corrections.
    harness.get_by_label("End conversation").click();
    harness.run();
    harness.get_by_label_contains("Download again").click();
    harness.run();
    assert_eq!(read("summary.md"), "# Saved later\n");
    assert_eq!(read("summary.original.md"), "# Old summary\n");
}

#[test]
fn claude_writes_project_notes() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Inbox/Old", "f_a");
    let base = root.path().canonicalize().unwrap();
    let claude = MockAssistant::new(move |task, on_event| {
        assert!(
            task.prompt
                .contains(&base.join("notes").display().to_string())
        );
        assert!(task.sandbox.can_write(&base.join("notes/alpha.md")));
        assert!(!task.sandbox.can_write(&base.join("Inbox/Old/summary.md")));
        std::fs::create_dir_all(base.join("notes")).unwrap();
        std::fs::write(base.join("notes/alpha.md"), "# Alpha\n").unwrap();
        on_event(Event::Refused(
            "rm -rf: execute tools are not allowed".into(),
        ));
        Ok("Wrote notes/alpha.md".into())
    });
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_notes_root(root.path())
        .with_assistant(claude);
    let mut harness = harness_with(app);

    open_claude_menu(&mut harness);
    harness
        .get_by_label("Update the project notes in notes/")
        .click();
    harness.run();
    assert!(root.path().join("notes/alpha.md").is_file());
    harness.get_by_label("Update the project notes");
    harness.get_by_label("refused: rm -rf: execute tools are not allowed");
    harness.get_by_label_contains("Claude updated the project notes in");

    // `notes/` is not a folder for recordings.
    let rescanned = PlinxApp::new_inline(MockBackend::sample()).with_notes_root(root.path());
    assert!(!rescanned.library().folders().contains(Path::new("notes")));
}

#[test]
fn claude_failure_is_shown() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Old", "f_a");
    let claude = MockAssistant::new(|_, _| Err("Claude is not logged in".into()));
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_notes_root(root.path())
        .with_assistant(claude);
    let mut harness = harness_with(app);
    harness.get_by_label("Oldest meeting").click();
    harness.run();
    harness.get_by_label("Check summary with Claude").click();
    harness.run();
    harness.get_by_label("Failed: Claude is not logged in");
    // The failure ends the conversation.
    let conversation = harness.state().conversation();
    assert!(matches!(
        conversation[conversation.len() - 2..],
        [Entry::Done(Err(_)), Entry::Ended]
    ));
    assert!(!harness.state().conversation_is_open());
    // The summary is untouched.
    assert_eq!(
        std::fs::read_to_string(root.path().join("Old/summary.md")).unwrap(),
        "# Saved earlier\n"
    );
}

#[test]
fn claude_needs_an_agent_and_a_saved_summary() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Old", "f_a");
    let mut harness =
        harness_with(PlinxApp::new_inline(MockBackend::sample()).with_notes_root(root.path()));
    harness.get_by_label("Oldest meeting").click();
    harness.run();
    let button = harness.get_by_label("Check summary with Claude");
    assert!(button.accesskit_node().is_disabled());

    let claude = MockAssistant::new(|_, _| Ok(String::new()));
    let mut harness = harness_with(
        PlinxApp::new_inline(MockBackend::sample())
            .with_notes_root(root.path())
            .with_assistant(claude),
    );
    harness.get_by_label("Oldest meeting").click();
    harness.run();
    assert!(
        !harness
            .get_by_label("Check summary with Claude")
            .accesskit_node()
            .is_disabled()
    );
    // Not saved yet: nothing to check.
    harness.get_by_label("Newest meeting").click();
    harness.run();
    assert!(
        harness
            .query_by_label("Check summary with Claude")
            .is_none()
    );
}

#[test]
fn claude_agent_is_set_in_parameters() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("plinx.json");
    write_config(&config, &tmp.path().join("notes"), false);
    let made: Arc<Mutex<Vec<String>>> = Arc::default();
    let factory = {
        let made = Arc::clone(&made);
        move |command: &str| {
            made.lock().unwrap().push(command.to_owned());
            if command.contains('\'') {
                return Err("unclosed quote".to_owned());
            }
            Ok(MockAssistant::new(|_, _| Ok(String::new())))
        }
    };
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_config_file(config.clone())
        .with_assistant_factory(factory);
    let mut harness = harness_with(app);
    // The default command, from the config.
    assert_eq!(
        *made.lock().unwrap(),
        ["npx -y @agentclientprotocol/claude-agent-acp"]
    );

    open_parameters(&mut harness);
    set_field(&mut harness, "Claude agent (ACP):", "my-agent 'oops");
    harness.get_by_label("OK").click();
    harness.run();
    harness.get_by_label("Claude agent: unclosed quote");

    set_field(&mut harness, "Claude agent (ACP):", "my-agent --acp");
    harness.get_by_label("OK").click();
    harness.run();
    assert!(harness.query_by_label("Parameters").is_none());
    assert_eq!(harness.state().agent_command(), "my-agent --acp");
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("my-agent --acp"), "{saved}");
    assert!(saved.contains(r#""agent_model": "opus""#), "{saved}");

    open_parameters(&mut harness);
    set_field(&mut harness, "Claude model:", "sonnet");
    harness.get_by_label("OK").click();
    harness.run();
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains(r#""agent_model": "sonnet""#), "{saved}");

    // Empty: no Claude.
    open_parameters(&mut harness);
    set_field(&mut harness, "Claude agent (ACP):", "");
    harness.get_by_label("OK").click();
    harness.run();
    harness.get_by_label("Oldest meeting").click();
    harness.run();
    open_claude_menu(&mut harness);
    assert!(
        harness
            .get_by_label("Update the project notes in notes/")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn saved_data_is_not_downloaded_again() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Old", "f_a"); // its summary is saved
    let mut harness =
        harness_with(PlinxApp::new_inline(MockBackend::sample()).with_notes_root(root.path()));

    harness.get_by_label("Select all").click();
    harness.run();
    harness.get_by_label("Summaries").click();
    harness.run();
    let summary = root.path().join("Old/summary.md");
    assert_eq!(
        std::fs::read_to_string(&summary).unwrap(),
        "# Saved earlier\n"
    );
    assert!(
        harness
            .state()
            .download_state("f_a", ContentKind::Summary)
            .is_none()
    );
    harness.get_by_label_contains("Skipped 1 file(s) already saved");
    harness.get_by_label("1 saved"); // f_c; f_b has no summary
    harness.get_by_label("1 failed");

    // In the details, what is saved cannot be downloaded again, the rest can.
    harness.get_by_label("Oldest meeting").click();
    harness.run();
    let disabled = |harness: &Harness<'static, PlinxApp>, label: &str| {
        harness.get_by_label(label).accesskit_node().is_disabled()
    };
    assert!(disabled(&harness, "Download summary"));
    assert!(!disabled(&harness, "Download audio"));
    harness.get_by_label("Download all 3").click();
    harness.run();
    assert!(root.path().join("Old/audio.ogg").is_file());
    assert!(root.path().join("Old/transcript.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(&summary).unwrap(),
        "# Saved earlier\n"
    );
    assert!(disabled(&harness, "Download all 3"));
}

#[test]
fn sync_downloads_a_recording_again() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Old", "f_a");
    let mut harness =
        harness_with(PlinxApp::new_inline(MockBackend::sample()).with_notes_root(root.path()));

    // One sync button per row, in list order: newest, middle, oldest.
    let buttons: Vec<_> = harness.get_all_by_label("↻").collect();
    assert_eq!(buttons.len(), 3);
    buttons[2].click();
    harness.run();

    let note = root.path().join("Old");
    let read = |f: &str| std::fs::read_to_string(note.join(f)).unwrap();
    assert_eq!(read("summary.md"), "# Old summary\n"); // replaced
    assert_eq!(read("audio.ogg"), "audio of f_a");
    assert!(read("transcript.txt").contains("f_a"));
    let meta = read("metadata.json"); // refreshed from the details
    assert!(
        meta.contains("Oldest meeting") && meta.contains("2026-11-10T08:30:00.000Z"),
        "{meta}"
    );
    assert_eq!(read("id.txt"), "f_a\n");
    harness.get_by_label("Downloading “Oldest meeting” again");
    harness.get_by_label("3 saved");
    // Nothing else was downloaded.
    assert!(!root.path().join("Newest meeting").exists());

    // The same from the details, for a recording without a summary.
    harness.get_by_label("Middle meeting").click();
    harness.run();
    harness.get_by_label_contains("Download again").click();
    harness.run();
    let middle = root.path().join("Middle meeting");
    assert!(middle.join("audio.ogg").is_file() && middle.join("transcript.txt").is_file());
    assert!(!middle.join("summary.md").exists());
    harness.get_by_label("5 saved");
    assert!(harness.query_by_label_contains("failed").is_none());
}

/// Types `text` to Claude and sends it.
fn send_to_claude(harness: &mut Harness<'static, PlinxApp>, text: &str) {
    harness.get_by_label("Message to Claude:").focus();
    harness.run();
    harness.get_by_label("Message to Claude:").type_text(text);
    harness.run();
    harness
        .get_by(|n| n.role() == Role::Button && n.label().is_some_and(|l| l.starts_with("Send")))
        .click();
    harness.run();
}

#[test]
fn claude_asks_and_the_answers_are_kept() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Old", "f_a");
    let base = root.path().canonicalize().unwrap();
    let knowledge = base.join("CLAUDE.md");
    let question = "Nothing fixed yet.\n\n## Questions\n1. Is it “Tweezer”?";
    let claude = MockAssistant::new(move |turn, on_event| match turn.number {
        1 => {
            assert!(turn.sandbox.can_write(&knowledge));
            assert!(turn.prompt.contains(&knowledge.display().to_string()));
            on_event(Event::Text(question.into()));
            Ok(question.into())
        }
        // The same session: Claude remembers its question.
        2 => {
            assert!(turn.prompt.starts_with("Yes, Tweezer."), "{}", turn.prompt);
            assert!(
                turn.prompt.contains("CLAUDE.md"),
                "a reminder to keep the answers"
            );
            std::fs::write(&knowledge, "# Terms and spellings\n\n- Tweezer\n").unwrap();
            std::fs::write(base.join("Old/summary.md"), "# Tweezer\n").unwrap();
            on_event(Event::Text("Recorded it.".into()));
            Ok("Recorded it.".into())
        }
        n => panic!("unexpected turn {n}"),
    });
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_notes_root(root.path())
        .with_assistant(claude);
    let mut harness = harness_with(app);

    harness.get_by_label("Oldest meeting").click();
    harness.run();
    harness.get_by_label("Check summary with Claude").click();
    harness.run();
    harness.get_by_label("Claude has questions: answer them in the Claude panel");
    harness.get_by_label(
        "Claude has questions: answer them here. Your answers are kept in CLAUDE.md.",
    );
    assert!(harness.state().conversation_is_open());

    send_to_claude(&mut harness, "Yes, Tweezer.");
    assert_eq!(
        std::fs::read_to_string(root.path().join("CLAUDE.md")).unwrap(),
        "# Terms and spellings\n\n- Tweezer\n"
    );
    harness.get_by_label("Tweezer"); // the summary, shown again from its file
    let review = std::fs::read_to_string(root.path().join("Old/review.md")).unwrap();
    assert!(
        review.starts_with("Nothing fixed yet.") && review.ends_with("---\n\nRecorded it.\n"),
        "{review}"
    );
    harness.get_by_label("You:");
    assert!(
        harness
            .query_by_label_contains("Claude has questions")
            .is_none()
    );
    assert!(
        harness
            .state()
            .conversation()
            .iter()
            .any(|e| matches!(e, Entry::User(text) if text.starts_with("Yes, Tweezer.")))
    );

    harness.get_by_label("End conversation").click();
    harness.run();
    assert!(!harness.state().conversation_is_open());
    harness.get_by_label("Conversation ended.");
}

#[test]
fn chat_about_the_notes() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Old", "f_a");
    let base = root.path().canonicalize().unwrap();
    let turns: Arc<Mutex<Vec<usize>>> = Arc::default();
    let claude = {
        let turns = Arc::clone(&turns);
        MockAssistant::new(move |turn, on_event| {
            turns.lock().unwrap().push(turn.number);
            assert!(turn.sandbox.can_write(&base.join("CLAUDE.md")));
            assert!(!turn.sandbox.can_write(&base.join("Old/summary.md")));
            let answer = match turn.prompt {
                "And who decided?" => "Alice did.",
                p if p.ends_with("What did we decide?") => "To ship on Friday.",
                p => panic!("unexpected prompt {p}"),
            };
            on_event(Event::Text(answer.into()));
            Ok(answer.into())
        })
    };
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_notes_root(root.path())
        .with_assistant(claude);
    let mut harness = harness_with(app);
    harness.get_by_label("Claude conversation").click();
    harness.run();

    send_to_claude(&mut harness, "What did we decide?");
    harness.get_by_label("Conversation about the notes");
    harness.get_by_label("To ship on Friday.");
    // A follow-up goes to the same session, as typed.
    send_to_claude(&mut harness, "And who decided?");
    harness.get_by_label("Alice did.");
    harness.get_by_label("End conversation").click();
    harness.run();
    // The next message starts a new conversation.
    send_to_claude(&mut harness, "What did we decide?");
    assert_eq!(*turns.lock().unwrap(), [1, 2, 1]);
}

/// The informative lines of the conversation.
fn infos(harness: &Harness<'static, PlinxApp>) -> Vec<String> {
    harness
        .state()
        .conversation()
        .iter()
        .filter_map(|e| match e {
            Entry::Event(Event::Info(text)) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn claude_renames_the_folder_and_the_vocabulary_is_uploaded() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Inbox/Old meting", "f_a");
    std::fs::write(root.path().join("idx"), "f_a\tInbox/Old meting\n").unwrap();
    let base = root.path().canonicalize().unwrap();
    let claude = MockAssistant::new(move |turn, _| {
        let vocabulary = base.join("vocabulary.txt");
        assert!(turn.sandbox.can_write(&vocabulary));
        assert!(turn.prompt.contains("## Renames"));
        std::fs::write(&vocabulary, "PascalGo\nOCAM\n").unwrap();
        Ok(format!(
            "Fixed two terms.\n\n## Renames\n\
             - `{}` -> Old meeting\n- Inbox/Nope -> Something\n",
            base.join("Inbox/Old meting").display()
        ))
    });
    let backend = MockBackend {
        takes_vocabulary: true,
        ..MockBackend::sample()
    };
    let vocabularies = Arc::clone(&backend.vocabularies);
    let app = PlinxApp::new_inline(backend)
        .with_notes_root(root.path())
        .with_assistant(claude);
    let mut harness = harness_with(app);
    harness.get_by_label("Oldest meeting").click();
    harness.run();
    harness.get_by_label("Check summary with Claude").click();
    harness.run();

    let note = root.path().join("Inbox/Old meeting");
    assert!(note.join("review.md").is_file() && note.join("summary.md").is_file());
    assert!(!root.path().join("Inbox/Old meting").exists());
    assert_eq!(
        std::fs::read_to_string(root.path().join("idx")).unwrap(),
        "f_a\tInbox/Old meeting\n"
    );
    assert_eq!(*vocabularies.lock().unwrap(), ["PascalGo\nOCAM\n"]);
    assert_eq!(
        infos(&harness),
        [
            "Renamed /Inbox/Old meting to /Inbox/Old meeting",
            "Not renamed: /Inbox/Nope is not a recording folder",
            "The note's folder was renamed: this conversation ends",
            "Uploaded the vocabulary to Plaud (2 terms)",
        ]
    );
    // Its session could only write in the old folder.
    assert!(!harness.state().conversation_is_open());
    assert!(harness.state().conversation().contains(&Entry::Ended));
    // The renamed note is still that recording's.
    harness.get_by_label_contains("Download again").click();
    harness.run();
    assert!(note.join("audio.ogg").is_file());
}

#[test]
fn vocabulary_is_uploaded_only_when_claude_changes_it() {
    let root = tempfile::tempdir().unwrap();
    existing_note(root.path(), "Old", "f_a");
    let base = root.path().canonicalize().unwrap();
    let claude = MockAssistant::new(move |turn, _| {
        if turn.prompt.ends_with("Add PascalGo") {
            std::fs::write(base.join("vocabulary.txt"), "PascalGo\n").unwrap();
        }
        Ok("Done.".into())
    });
    let app = PlinxApp::new_inline(MockBackend::sample())
        .with_notes_root(root.path())
        .with_assistant(claude);
    let mut harness = harness_with(app);
    open_claude_menu(&mut harness);
    assert!(
        harness
            .get_by_label("Upload the vocabulary to Plaud")
            .accesskit_node()
            .is_disabled()
    );
    harness.key_press(egui::Key::Escape);
    harness.run();
    harness.get_by_label("Claude conversation").click();
    harness.run();

    send_to_claude(&mut harness, "Hello");
    assert!(infos(&harness).is_empty());
    send_to_claude(&mut harness, "Add PascalGo");
    // This backend (like today's plaud CLI) cannot take it: the file is kept for later.
    let unsupported =
        "Vocabulary: 1 terms in vocabulary.txt, not uploaded to Plaud: not with this mock";
    assert_eq!(infos(&harness), [unsupported]);
    send_to_claude(&mut harness, "Add PascalGo");
    assert_eq!(infos(&harness).len(), 1, "unchanged: not uploaded again");

    open_claude_menu(&mut harness);
    harness
        .get_by_label("Upload the vocabulary to Plaud")
        .click();
    harness.run();
    assert_eq!(infos(&harness), [unsupported, unsupported]);
}
