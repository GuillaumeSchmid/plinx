//! What Plinx asks Claude to do with the notes.

use std::path::Path;

use crate::library::{KNOWLEDGE_FILE, METADATA_FILE, PROJECTS_DIR, SUMMARY_FILE, TRANSCRIPT_FILE};

/// The heading under which Claude asks the user what it is unsure about.
pub const QUESTIONS_HEADING: &str = "## Questions";

/// How the notes folder is organized, and how to use and keep `CLAUDE.md`: for every
/// prompt that starts a session.
fn context(root: &Path) -> String {
    format!(
        "The folder {root} holds notes of meetings and conversations recorded with a Plaud \
         recorder, saved by the Plinx app. Each recording has its own folder (possibly inside \
         subfolders), with `{METADATA_FILE}` (its id, name and start date), `{SUMMARY_FILE}` (an \
         AI summary in markdown) and `{TRANSCRIPT_FILE}` (a machine-made transcript, whose names \
         and technical terms are often misheard). The `{PROJECTS_DIR}/` folder, if there is one, \
         holds files that summarize the state of each project or subject across all notes.\n\n\
         `{knowledge}` holds what the user taught you about these notes: people and their \
         roles, organizations, projects, the right spelling of names and terms, conventions. \
         Read it first, if it exists, and follow it.\n\n\
         When you have a doubt that the notes cannot settle (how a name is spelled, who someone \
         is, what an acronym means, which project something belongs to), do not guess: end your \
         answer with a `{QUESTIONS_HEADING}` section (that exact heading, whatever the language), \
         a short numbered list giving your best guess for each question. The user answers in \
         the next message.\n\n\
         Keep `{knowledge}` up to date: whenever the user answers or tells you something about \
         the notes, and whenever you establish a fact for sure that will help next time (such \
         as the right spelling of a name), record it there. Create the file if needed; keep it \
         short and organized under headings such as People, Organizations, Projects, Terms and \
         spellings, Conventions; update entries instead of repeating them. It is a file you \
         may always change.",
        root = root.display(),
        knowledge = root.join(KNOWLEDGE_FILE).display(),
    )
}

/// Asks Claude to correct the summary of the note in `note_dir` (relative to `root`).
pub fn review_summary(root: &Path, note_dir: &Path, name: &str) -> String {
    let dir = root.join(note_dir);
    format!(
        "{context}\n\n\
         Check the summary of the recording “{name}”: `{summary}`. Its transcript is \
         `{transcript}`.\n\n\
         1. Coherence: the summary must match the transcript, not contradict itself, and \
         attribute decisions, opinions and actions to the right people.\n\
         2. Terms: check the spelling of the names of people, companies, products, devices, \
         technologies and projects. Use `{KNOWLEDGE_FILE}` and the other notes (their summaries, \
         and the files in `{PROJECTS_DIR}/`) to find the right and consistent spelling; search \
         them for similar names rather than guessing.\n\
         3. Correct `{summary}` in place: keep its language, structure and markdown formatting, \
         and change only what is wrong. Apart from `{KNOWLEDGE_FILE}`, it is the only file you \
         may change.\n\n\
         Then answer with a short markdown list of the corrections you made, or say that none \
         were needed, and ask your questions as said above.",
        context = context(root),
        summary = dir.join(SUMMARY_FILE).display(),
        transcript = dir.join(TRANSCRIPT_FILE).display(),
    )
}

/// Asks Claude to write the state of every project into `<root>/notes/`, one file per subject.
pub fn update_projects(root: &Path) -> String {
    let projects = root.join(PROJECTS_DIR);
    format!(
        "{context}\n\n\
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
         `{projects}/` and `{KNOWLEDGE_FILE}`; do not change anything else.\n\n\
         Then answer with a short list of the files you wrote and what changed, and ask your \
         questions as said above.",
        context = context(root),
        projects = projects.display(),
    )
}

/// Starts a conversation about the notes with what the user typed.
pub fn chat(root: &Path, message: &str) -> String {
    format!(
        "{context}\n\n\
         The user wants to talk with you about these notes. Answer from the notes, citing the \
         ones you use (their name and date). Do not change any file other than \
         `{KNOWLEDGE_FILE}`.\n\n\
         The user says:\n\n{message}",
        context = context(root),
    )
}

/// What the user typed after Claude asked questions: with a reminder to keep their answers.
pub fn answers(root: &Path, message: &str) -> String {
    format!(
        "{message}\n\n(Record what these answers teach in `{}`, then apply them.)",
        root.join(KNOWLEDGE_FILE).display()
    )
}

/// Whether Claude's answer ends with questions for the user.
pub fn asks_questions(answer: &str) -> bool {
    answer
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case(QUESTIONS_HEADING))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_questions() {
        assert!(asks_questions(
            "Fixed two names.\n\n## Questions\n1. Is it Tweezer?"
        ));
        assert!(asks_questions("## questions  \n1. x"));
        assert!(!asks_questions(
            "No questions.\n### Questions asked earlier"
        ));
    }

    #[test]
    fn prompts_point_to_the_knowledge_file() {
        let root = Path::new("/notes");
        for prompt in [
            review_summary(root, Path::new("A"), "A"),
            update_projects(root),
            chat(root, "hello"),
        ] {
            assert!(prompt.contains("/notes/CLAUDE.md"), "{prompt}");
            assert!(prompt.contains(QUESTIONS_HEADING));
        }
        assert!(chat(root, "What did we decide?").ends_with("What did we decide?"));
        assert!(answers(root, "1. Yes").starts_with("1. Yes"));
    }
}
