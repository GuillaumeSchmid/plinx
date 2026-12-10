//! Smoke tests against the real `plaud` CLI. They need a logged-in CLI on PATH:
//! `cargo test --test cli -- --ignored`

use plinx::CliBackend;
use plinx::plaud::{Backend, PAGE_SIZE};

#[test]
#[ignore = "needs a logged-in `plaud` CLI"]
fn real_cli_lists_and_reads() {
    let cli = CliBackend::default();
    let files = cli.list_page(1, PAGE_SIZE).expect("plaud files");
    assert!(!files.is_empty(), "no recordings on this account");
    let first = &files[0];
    let details = cli.details(&first.id).expect("plaud file");
    assert_eq!(details.id, first.id);
    assert!(
        details.start_at.starts_with(&first.date),
        "{details:?} vs {first:?}"
    );
    if details.summary {
        assert!(!cli.summary(&first.id).expect("plaud summary").is_empty());
    }
    if details.transcript {
        assert!(
            !cli.transcript(&first.id)
                .expect("plaud transcript")
                .is_empty()
        );
    }
    assert!(cli.details("f_doesnotexist").is_err());
}

#[test]
#[ignore = "needs a logged-in `plaud` CLI; downloads one short recording"]
fn real_cli_downloads_audio() {
    let cli = CliBackend::default();
    let files = cli.list_page(1, PAGE_SIZE).expect("plaud files");
    // Durations look like `6m13s` or `1h22m`: pick a short one.
    let short = files
        .iter()
        .filter(|f| !f.duration.contains('h'))
        .min_by_key(|f| {
            f.duration
                .split('m')
                .next()
                .and_then(|m| m.parse::<u32>().ok())
        })
        .expect("a recording under an hour");
    let dir = tempfile::tempdir().unwrap();
    let path = cli
        .download_audio(&short.id, &dir.path().join("audio"))
        .expect("audio");
    let size = std::fs::metadata(&path).unwrap().len();
    println!("{} -> {} ({size} bytes)", short.id, path.display());
    assert!(size > 10_000);
}
