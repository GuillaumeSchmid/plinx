//! UI tests driven by egui_kittest, against an in-memory Plaud backend.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use egui::accesskit::{Role, Toggled};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use plinx::PlinxApp;
use plinx::app::Loadable;
use plinx::plaud::{Backend, ContentKind, FileDetails, FileEntry, Result};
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
    fn list_page(&self, page: u32, page_size: u32) -> Result<Vec<FileEntry>> {
        self.calls.lock().unwrap().push(format!("files {page}"));
        if let Some(e) = &self.list_error {
            return Err(e.clone());
        }
        let skip = ((page - 1) * page_size) as usize;
        Ok(self
            .recordings
            .iter()
            .skip(skip)
            .take(page_size as usize)
            .map(|r| FileEntry {
                id: r.id.into(),
                name: r.name.chars().take(10).collect(), // the CLI truncates names
                date: r.start_at[..10].into(),
                duration: "10m00s".into(),
            })
            .collect())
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
        let path = dest_stem.with_extension("ogg");
        std::fs::write(&path, format!("audio of {id}")).map_err(|e| e.to_string())?;
        Ok(path)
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

#[test]
fn notes_root_is_saved_in_the_config_file() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config/plinx.json");
    let notes = tmp.path().join("my notes");
    existing_note(&notes, "Team/Note", "f_b");

    let app = PlinxApp::new_inline(MockBackend::sample()).with_config_file(config.clone());
    let mut harness = harness_with(app);
    harness.get_by_label("Notes root:").focus();
    harness.run();
    harness.key_combination_modifiers(egui::Modifiers::COMMAND, &[egui::Key::A]);
    harness.run();
    harness
        .get_by_label("Notes root:")
        .type_text(&notes.display().to_string());
    harness.run();
    harness.get_by_label("Use this root").click();
    harness.run();
    harness.get_by_label_contains("· saved in /Team");
    assert_eq!(harness.state().library().root(), notes);

    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("my notes"), "{saved}");
    let reloaded = PlinxApp::new_inline(MockBackend::sample()).with_config_file(config);
    assert_eq!(reloaded.library().root(), notes);
    assert!(reloaded.library().note("f_b").is_some());
}
