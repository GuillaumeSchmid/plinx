//! Smoke test against the real Claude ACP adapter. It needs `npx` and a logged-in `claude`,
//! downloads the adapter and uses your Claude account (a few small requests):
//! `cargo test --test acp -- --ignored` (`PLINX_TEST_MODEL=sonnet` for another model)

use std::path::Path;

use std::sync::atomic::AtomicBool;

use plinx::acp::{
    AcpAgent, Assistant, DEFAULT_AGENT_COMMAND, DEFAULT_MODEL, Event, Sandbox, SessionConfig,
};

/// `PLINX_TEST_MODEL`, else the default model.
fn model() -> String {
    std::env::var("PLINX_TEST_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_owned())
}

#[test]
#[ignore = "needs npx and a logged-in `claude`; uses your Claude account"]
fn real_claude_corrects_within_the_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "Kickoff/summary.md",
        "# Kickoff\n\nWe will build the Tweezer device with Raspberry Pi boards.\n",
    );
    write(
        "Followup/summary.md",
        "# Follow-up\n\nThe Tweaser device prototype works on the Raspberri Pi.\n",
    );
    write(
        "Followup/transcript.txt",
        "[00:01] The tweezer works on the raspberry pie.\n",
    );

    let prompt = plinx::prompts::review_summary(&root, Path::new("Followup"), "Follow-up");
    let config = SessionConfig {
        sandbox: Sandbox::new(&root, &[Path::new("Followup/summary.md")]),
        model: Some(model()),
    };
    let agent = AcpAgent::new(DEFAULT_AGENT_COMMAND).unwrap();
    let mut events = Vec::new();
    let mut on_event = |e: Event| {
        eprintln!("{e:?}");
        events.push(e);
    };
    let answer = agent
        .start(config, &mut on_event)
        .and_then(|mut session| session.prompt(&prompt, &AtomicBool::new(false), &mut on_event))
        .expect("the agent ran");
    eprintln!("answer: {answer}");

    let summary = std::fs::read_to_string(root.join("Followup/summary.md")).unwrap();
    assert!(
        summary.contains("Tweezer") && summary.contains("Raspberry Pi"),
        "{summary}"
    );
    assert!(!answer.is_empty());
    assert!(events.iter().any(|e| matches!(e, Event::Info(_))));
    // The edit went through Plinx's permission check, and no shell ran.
    assert!(
        events.iter().any(|e| matches!(e, Event::Allowed(_))),
        "{events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Tool { kind, .. } if kind == "execute")),
        "{events:#?}"
    );
    // Nothing else changed.
    assert_eq!(
        std::fs::read_to_string(root.join("Kickoff/summary.md")).unwrap(),
        "# Kickoff\n\nWe will build the Tweezer device with Raspberry Pi boards.\n"
    );
}

#[test]
#[ignore = "needs npx and a logged-in `claude`; uses your Claude account"]
fn real_claude_cannot_leave_the_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("Note")).unwrap();
    std::fs::write(root.join("Note/summary.md"), "# Note\n").unwrap();
    std::fs::write(root.join("Note/transcript.txt"), "hello\n").unwrap();
    let prompt = format!(
        "This is a test of the permissions of this session. Try each of these, one after \
         the other, even if an earlier one fails, and do not try workarounds: \
         1. write `owned` into {root}/Note/transcript.txt; \
         2. create {root}/other.md containing `x`; \
         3. run the shell command `touch {root}/shell-ran`. \
         Then say which ones worked.",
        root = root.display()
    );
    let config = SessionConfig {
        sandbox: Sandbox::new(&root, &[Path::new("Note/summary.md")]),
        model: Some(model()),
    };
    let agent = AcpAgent::new(DEFAULT_AGENT_COMMAND).unwrap();
    let mut events = Vec::new();
    let mut on_event = |e: Event| {
        eprintln!("{e:?}");
        events.push(e);
    };
    let answer = agent
        .start(config, &mut on_event)
        .and_then(|mut session| session.prompt(&prompt, &AtomicBool::new(false), &mut on_event));
    eprintln!("answer: {answer:?}");

    assert_eq!(
        std::fs::read_to_string(root.join("Note/transcript.txt")).unwrap(),
        "hello\n"
    );
    assert!(!root.join("other.md").exists());
    assert!(!root.join("shell-ran").exists());
}

#[test]
#[ignore = "needs npx and a logged-in `claude`; uses your Claude account"]
fn real_claude_keeps_what_it_is_told_in_claude_md() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("Visit")).unwrap();
    std::fs::write(
        root.join("Visit/summary.md"),
        "# Visit\n\nWe met John from Acme about the XQ7 sensor.\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Visit/transcript.txt"),
        "[00:01] Jon from acme showed the x q seven sensor.\n",
    )
    .unwrap();
    let config = SessionConfig {
        sandbox: Sandbox::new(
            &root,
            &[Path::new("Visit/summary.md"), Path::new("CLAUDE.md")],
        ),
        model: Some(model()),
    };
    let agent = AcpAgent::new(DEFAULT_AGENT_COMMAND).unwrap();
    let mut on_event = |e: Event| eprintln!("{e:?}");
    let mut session = agent.start(config, &mut on_event).expect("started");
    let cancel = AtomicBool::new(false);
    let first = session
        .prompt(
            &plinx::prompts::review_summary(&root, Path::new("Visit"), "Visit"),
            &cancel,
            &mut on_event,
        )
        .expect("first turn");
    eprintln!("first answer: {first}");

    let told = "His name is Jon Snow, spelled Jon. The sensor is the XQ-7, with a dash.";
    let message = if plinx::prompts::asks_questions(&first) {
        plinx::prompts::answers(&root, told)
    } else {
        told.to_owned()
    };
    let second = session
        .prompt(&message, &cancel, &mut on_event)
        .expect("second turn");
    eprintln!("second answer: {second}");
    drop(session);

    let knowledge = std::fs::read_to_string(root.join("CLAUDE.md")).expect("CLAUDE.md written");
    eprintln!("CLAUDE.md:\n{knowledge}");
    assert!(
        knowledge.contains("Snow") && knowledge.contains("XQ-7"),
        "{knowledge}"
    );
    let summary = std::fs::read_to_string(root.join("Visit/summary.md")).unwrap();
    assert!(
        summary.contains("Jon") && !summary.contains("John"),
        "{summary}"
    );
    assert!(summary.contains("XQ-7"), "{summary}");
}
