# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Plinx is a Rust (edition 2024) egui/eframe desktop app that lists Plaud recordings, shows their details and markdown AI summary, and saves audio, summary and transcript into a local folder of "notes". It never calls the Plaud API itself: it shells out to the `plaud` CLI (`npm install -g @plaud-ai/cli`, then `plaud login`).

## Commands

```bash
cargo run                                   # run the app (plaud: File > Parameters… setting, else $PLAUD_BIN, else on PATH, else the newest in $NVM_DIR or ~/.nvm)
PLAUD_BIN=/path/to/plaud cargo run          # use another plaud executable (when none is set in the parameters)
cargo test                                  # unit tests + UI tests (no network, no CLI needed)
cargo test --test ui                        # only the egui_kittest UI tests
cargo test --test ui downloads_into         # a single test, by name substring
cargo test --test cli -- --ignored          # smoke tests against the real, logged-in `plaud` CLI
cargo clippy --all-targets
cargo build --release && cargo deb          # Debian package (metadata in Cargo.toml, desktop file in packaging/)
```

## Architecture

- `src/plaud.rs` — the `Backend` trait (everything the UI needs from Plaud) and `CliBackend`, which runs `plaud files|file|summary|transcript|audio` with `NO_COLOR`/`PLAUD_NO_UPDATE_NOTIFIER` set (and, for an absolute program path, its folder first on PATH so the `#!/usr/bin/env node` script finds its own nvm `node`) and **parses the CLI's human-readable output** (the `files` table, the `key: value` block of `file`, the URL printed by `audio`). Errors are `String`s (`Result<T> = Result<T, String>`), extracted from the CLI's `✗ [CODE] message` line. If the CLI output format changes, the parsers and their fixture strings in the unit tests are what to update. `summary`/`transcript` are read via `-o <tempfile>`; audio is fetched from the signed URL with `ureq` through a `.part` file.
- `src/library.rs` — the notes on disk. A note is any folder (up to 8 levels under the notes root, dot-folders skipped) containing a `metadata.json` with a non-empty `id`; it may also hold `id.txt` (the id alone, written with every download; not used to recognize notes), `summary.md`, `transcript.txt`, `audio.<ext>`. Every other folder is a user subfolder. Notes are identified by metadata, not path, so users can move them by hand; a recording that already has a note always downloads into that note's folder. New note folders are named from the sanitized recording name, disambiguated with the last 6 chars of the id.
- `src/config.rs` — `notes_root`, `target_folder`, `plaud_bin` (empty: automatic) and `download_all_at_start` (default true) in `$XDG_CONFIG_HOME/plinx/config.json` (default notes root `~/Documents/Plaud`). Missing fields and unreadable config silently fall back to defaults. Notes root, plaud executable and the startup download are edited in the File > Parameters… modal (Ctrl+,), applied on OK; the target folder stays in the bottom bar.
- `src/app.rs` — `PlinxApp`, all UI and state. Backend calls never run in the UI code directly: `spawn` sends a job to an `Executor`, the job sends a `Msg` back over an mpsc channel and requests a repaint, and `poll` applies messages at the start of each frame. There are three pools: *background* (listing pages + per-recording details), *foreground* (content the user opened, downloads) and *sync* (the startup download), so user actions aren't stuck behind the details fan-out or the bulk download. The backend is rebuilt by a factory (`PlinxApp::new(make_backend)` / `with_backend_factory`) when the plaud executable setting changes, which also relists. The startup download (`download_all`) runs once per session, as soon as the listing and all details are done and the notes root exists: it queues every available kind not already saved, and writes missing `id.txt` files in existing notes. Listing is paginated with `PAGE_SIZE = 100`: a full page triggers the next one. A `generation` counter is bumped on refresh so `Page`/`Details` messages from an older listing are dropped. Rows are sorted newest first by details' `start_at` (falling back to the list date). Download results are only recorded in the `Library` if the notes root didn't change meanwhile.
- `src/main.rs` — thin eframe wrapper; `PlinxApp::ui(&mut Ui)` draws everything, which is what lets tests drive it without a window.

## Testing

`tests/ui.rs` drives the real `PlinxApp` with `egui_kittest` (queried via AccessKit labels/roles) against an in-memory `MockBackend` that records its calls. Tests build the app with `PlinxApp::new_inline(...)` (`Executor::Inline` runs jobs synchronously, so results are deterministic) and `.with_notes_root(tempdir)` so nothing touches the user's config or notes; `PlinxApp::new` would load and save the real config file. `new_inline` apps don't download all at startup unless `.with_download_all_at_start(true)` or a config file says so. Before `.with_config_file(path)`, write that file with a temp `notes_root` (`write_config`): a missing file means the real `~/Documents/Plaud`, and the startup download is on by default. New UI behavior should be covered there, new parsing in the unit tests of `plaud.rs`.
