//! Smoke tests against the real `plaud` CLI. They need a logged-in CLI on PATH:
//! `cargo test --test cli -- --ignored`

use plinx::CliBackend;
use plinx::plaud::{Backend, PAGE_SIZE};

#[test]
#[ignore = "needs a logged-in `plaud` CLI"]
fn real_cli_lists_and_reads() {
    let cli = CliBackend::default();
    let files = cli.list_page(None, PAGE_SIZE).expect("listing").entries;
    assert!(!files.is_empty(), "no recordings on this account");
    // Pages follow each other.
    let first_page = cli.list_page(None, 2).expect("first page");
    if files.len() > 2 {
        let cursor = first_page.next.as_deref().expect("a next page");
        let second = cli.list_page(Some(cursor), 2).expect("second page");
        assert_eq!(second.entries[0].id, files[2].id);
    }
    let first = &files[0];
    let details = cli.details(&first.id).expect("plaud file");
    assert_eq!(details.id, first.id);
    assert!(
        details.start_at.starts_with(&first.date),
        "{details:?} vs {first:?}"
    );
    if details.summary {
        let summary = cli.summary(&first.id).expect("summary");
        assert!(
            summary.contains('#'),
            "markdown: {}",
            &summary[..summary.len().min(200)]
        );
    }
    if details.transcript {
        let transcript = cli.transcript(&first.id).expect("transcript");
        assert!(
            transcript.starts_with('['),
            "{}",
            &transcript[..transcript.len().min(200)]
        );
        println!(
            "{}",
            transcript
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(40)
                .collect::<String>()
        );
    }
    assert!(cli.details("f_doesnotexist").is_err());
}

#[test]
#[ignore = "needs a logged-in `plaud` CLI; downloads one short recording"]
fn real_cli_downloads_audio() {
    let cli = CliBackend::default();
    let files = cli.list_page(None, PAGE_SIZE).expect("listing").entries;
    // Durations look like `45s`, `6m13s` or `1h02m03s`: pick a short one.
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

#[test]
#[ignore = "needs a `plaud` CLI"]
fn real_cli_cannot_upload_vocabulary_yet() {
    use plinx::plaud::VocabularyUpload;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("vocabulary.txt");
    std::fs::write(&file, "PascalGo\n").unwrap();
    let result = CliBackend::default().upload_vocabulary(&file).expect("help");
    println!("{result:?}");
    // Fails once a CLI can: then check the command Plinx runs (`upload_vocabulary`).
    assert!(matches!(result, VocabularyUpload::Unsupported(_)));
}
