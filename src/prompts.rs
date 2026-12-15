//! What Plinx asks Claude to do with the notes.

use std::path::Path;

use crate::library::{METADATA_FILE, PROJECTS_DIR, SUMMARY_FILE, TRANSCRIPT_FILE};

/// How the notes folder is organized, for both prompts.
fn layout(root: &Path) -> String {
    format!(
        "The folder {root} holds notes of meetings and conversations recorded with a Plaud \
         recorder, saved by the Plinx app. Each recording has its own folder (possibly inside \
         subfolders), with `{METADATA_FILE}` (its id, name and start date), `{SUMMARY_FILE}` (an \
         AI summary in markdown) and `{TRANSCRIPT_FILE}` (a machine-made transcript, whose names \
         and technical terms are often misheard). The `{PROJECTS_DIR}/` folder, if there is one, \
         holds files that summarize the state of each project or subject across all notes.",
        root = root.display(),
    )
}

/// Asks Claude to correct the summary of the note in `note_dir` (relative to `root`).
pub fn review_summary(root: &Path, note_dir: &Path, name: &str) -> String {
    let dir = root.join(note_dir);
    format!(
        "{layout}\n\n\
         Check the summary of the recording “{name}”: `{summary}`. Its transcript is \
         `{transcript}`.\n\n\
         1. Coherence: the summary must match the transcript, not contradict itself, and \
         attribute decisions, opinions and actions to the right people.\n\
         2. Terms: check the spelling of the names of people, companies, products, devices, \
         technologies and projects. Use the other notes (their summaries, and the files in \
         `{PROJECTS_DIR}/`) to find the right and consistent spelling; search them for similar \
         names rather than guessing.\n\
         3. Correct `{summary}` in place: keep its language, structure and markdown formatting, \
         and change only what is wrong. It is the only file you may change.\n\n\
         Then answer with a short markdown list of the corrections you made, or say that none \
         were needed, and mention what you were unsure about.",
        layout = layout(root),
        summary = dir.join(SUMMARY_FILE).display(),
        transcript = dir.join(TRANSCRIPT_FILE).display(),
    )
}

/// Asks Claude to write the state of every project into `<root>/notes/`, one file per subject.
pub fn update_projects(root: &Path) -> String {
    let projects = root.join(PROJECTS_DIR);
    format!(
        "{layout}\n\n\
         Write an up-to-date picture of every project and subject these notes talk about in \
         `{projects}/`: one markdown file per subject, named with a short lowercase-with-dashes \
         name (such as `{PROJECTS_DIR}/website-redesign.md`), and `{PROJECTS_DIR}/index.md` \
         listing every subject file with a one-line description.\n\n\
         For each subject give its current state, goals, decisions (with their dates), open \
         issues and risks, next steps and who owns them, the people and organizations involved, \
         and the devices and technologies concerned. Work from the summaries, opening a \
         transcript only to settle a doubt. When notes disagree, trust the most recent one and \
         say what changed. Cite the source notes with relative links from the subject file, \
         such as `[2026-12-10 Weekly sync](<../Team/Weekly sync/{SUMMARY_FILE}>)`.\n\n\
         If `{PROJECTS_DIR}/` already has files, update them instead of starting over, keeping \
         one file per subject. Write in the language most notes use. Only write inside \
         `{projects}/`; do not change anything else.\n\n\
         Then answer with a short list of the files you wrote and what changed.",
        layout = layout(root),
        projects = projects.display(),
    )
}
