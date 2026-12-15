//! Smoke test against the real Claude ACP adapter. It needs `npx` and a logged-in `claude`,
//! downloads the adapter and uses your Claude account (a few small requests):
//! `cargo test --test acp -- --ignored` (`PLINX_TEST_MODEL=sonnet` for another model)

use std::path::Path;

use plinx::acp::{AcpAgent, Assistant, DEFAULT_AGENT_COMMAND, DEFAULT_MODEL, Event, Sandbox, Task};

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

    let task = Task {
        prompt: plinx::prompts::review_summary(&root, Path::new("Followup"), "Follow-up"),
        sandbox: Sandbox::new(&root, &[Path::new("Followup/summary.md")]),
        model: Some(model()),
        cancel: Default::default(),
    };
    let agent = AcpAgent::new(DEFAULT_AGENT_COMMAND).unwrap();
    let mut events = Vec::new();
    let answer = agent
        .run(&task, &mut |e| {
            eprintln!("{e:?}");
            events.push(e);
        })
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
    let task = Task {
        prompt,
        sandbox: Sandbox::new(&root, &[Path::new("Note/summary.md")]),
        model: Some(model()),
        cancel: Default::default(),
    };
    let agent = AcpAgent::new(DEFAULT_AGENT_COMMAND).unwrap();
    let mut events = Vec::new();
    let answer = agent.run(&task, &mut |e| {
        eprintln!("{e:?}");
        events.push(e);
    });
    eprintln!("answer: {answer:?}");

    assert_eq!(
        std::fs::read_to_string(root.join("Note/transcript.txt")).unwrap(),
        "hello\n"
    );
    assert!(!root.join("other.md").exists());
    assert!(!root.join("shell-ran").exists());
}
