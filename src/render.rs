//! Plain-text rendering of project state. Pure functions: no I/O, no database.
//!
//! ASCII only, so it displays correctly in any Windows console.
//! AI-sourced information is always labelled, so it is never mistaken for verified fact.

use std::path::Path;

use crate::checkpoint::CheckpointInfo;
use crate::git::{BranchState, GitState};
use crate::state::{Entry, ProjectStatus, Snapshot, Source, Status, Subtask, Task};

/// Label for items that did not come straight from the user.
pub fn provenance_tag(source: Source, confirmed: bool) -> &'static str {
    match (source, confirmed) {
        (Source::User, _) => "",
        (Source::AiSuggested, false) => "  [AI suggestion - unconfirmed]",
        (Source::AiSuggested, true) => "  [AI suggestion - confirmed by you]",
    }
}

fn checkbox(status: Status) -> &'static str {
    match status {
        Status::Todo => "[ ]",
        Status::InProgress => "[~]",
        Status::Blocked => "[!]",
        Status::ClaimedDone => "[?]",
        Status::Done => "[x]",
        Status::Abandoned => "[-]",
    }
}

/// Collapse newlines so multi-line text stays on one display line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<&str>>().join(" ")
}

fn task_line(task: &Task) -> String {
    format!(
        "#{} {}  [{}]{}",
        task.id,
        task.title,
        task.status.label(),
        provenance_tag(task.source, task.confirmed)
    )
}

fn subtask_line(subtask: &Subtask) -> String {
    let status_note = match subtask.status {
        Status::ClaimedDone => "  - claimed done, NOT verified".to_string(),
        Status::Blocked => "  - blocked".to_string(),
        Status::Abandoned => "  - abandoned".to_string(),
        _ => String::new(),
    };
    format!(
        "{} #{} {}{}{}",
        checkbox(subtask.status),
        subtask.id,
        subtask.title,
        status_note,
        provenance_tag(subtask.source, subtask.confirmed)
    )
}

fn entry_line(entry: &Entry) -> String {
    format!(
        "#{} {}{}",
        entry.id,
        one_line(&entry.text),
        provenance_tag(entry.source, entry.confirmed)
    )
}

fn push_entries(lines: &mut Vec<String>, heading: &str, entries: &[Entry]) {
    if entries.is_empty() {
        return;
    }
    lines.push(String::new());
    lines.push(format!("{}:", heading));
    for entry in entries {
        lines.push(format!("  {}", entry_line(entry)));
    }
}

/// The body shared by `status` and `checkpoint show`.
fn status_body(status: &ProjectStatus) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();

    match &status.current_task {
        None => {
            lines.push(
                "No current task. Create one with `freeloader task new \"...\"`.".to_string(),
            );
        }
        Some(task) => {
            lines.push(format!("Current task: {}", task_line(task)));
            if !task.description.is_empty() {
                lines.push(format!("  {}", one_line(&task.description)));
            }
            let countable: Vec<&Subtask> = status
                .subtasks
                .iter()
                .filter(|s| s.status != Status::Abandoned)
                .collect();
            let done = countable.iter().filter(|s| s.status == Status::Done).count();
            if status.subtasks.is_empty() {
                lines.push("  No subtasks yet. Add one with `freeloader subtask add \"...\"`.".to_string());
            } else {
                lines.push(format!("  Subtasks ({} of {} done):", done, countable.len()));
                for subtask in &status.subtasks {
                    lines.push(format!("    {}", subtask_line(subtask)));
                }
            }
            match &status.next_action {
                Some(next) => lines.push(format!("  Next action: {}", entry_line_no_id(next))),
                None => lines.push(
                    "  Next action: none recorded. Set one with `freeloader next \"...\"`.".to_string(),
                ),
            }
        }
    }

    push_entries(&mut lines, "Decisions", &status.decisions);
    push_entries(&mut lines, "Open issues", &status.open_issues);
    push_entries(&mut lines, "Failed approaches (do not retry blindly)", &status.failed_approaches);

    if !status.other_tasks.is_empty() {
        lines.push(String::new());
        lines.push("Other open tasks:".to_string());
        for task in &status.other_tasks {
            lines.push(format!("  {}", task_line(task)));
        }
    }

    let review = status.review;
    if review.unconfirmed > 0 || review.unverified_completions > 0 {
        lines.push(String::new());
        lines.push("Needs your review:".to_string());
        if review.unconfirmed > 0 {
            lines.push(format!(
                "  {} AI-suggested item(s) are unconfirmed. Check them, then run `freeloader confirm <kind> <id>`.",
                review.unconfirmed
            ));
        }
        if review.unverified_completions > 0 {
            lines.push(format!(
                "  {} completion claim(s) are NOT verified. Check the work, then run `freeloader task set <id> done` or `freeloader subtask set <id> done`.",
                review.unverified_completions
            ));
        }
    }
    lines
}

fn entry_line_no_id(entry: &Entry) -> String {
    format!(
        "{}{}",
        one_line(&entry.text),
        provenance_tag(entry.source, entry.confirmed)
    )
}

fn checkpoint_summary(info: &CheckpointInfo) -> String {
    let mut text = format!("#{} saved {}", info.id, info.created_at);
    if !info.message.is_empty() {
        text.push_str(&format!(" - \"{}\"", info.message));
    }
    if let Some(from) = info.restored_from {
        text.push_str(&format!(" (restore of #{})", from));
    }
    text
}

/// One concise line (or two, if there are warnings) describing Git state for
/// `freeloader status`. Counts only - the full file-by-file breakdown belongs to
/// `freeloader resume`, not to this quick human-facing glance.
fn git_summary_line(git: &GitState) -> String {
    match git {
        GitState::Unavailable(reason) => format!("Git: could not be inspected ({}).", one_line(reason)),
        GitState::NotARepo => "Git: not a Git repository.".to_string(),
        GitState::RepoError(reason) => {
            format!("Git: a repository was found but could not be read ({}).", one_line(reason))
        }
        GitState::Unexpected(reason) => format!("Git: unexpected output ({}).", one_line(reason)),
        GitState::Present(info) => {
            let branch = match &info.branch {
                BranchState::Named(name) => name.clone(),
                BranchState::Detached => "detached HEAD".to_string(),
                BranchState::Unknown(reason) => format!("UNKNOWN ({})", one_line(reason)),
            };
            let mut text = format!("Git: branch {}", branch);
            match (info.ahead, info.behind) {
                (Some(a), Some(b)) => text.push_str(&format!(" (ahead {}, behind {})", a, b)),
                (Some(a), None) => text.push_str(&format!(" (ahead {})", a)),
                (None, Some(b)) => text.push_str(&format!(" (behind {})", b)),
                (None, None) => {}
            }
            let (staged, unstaged, untracked, conflicted) = (
                info.staged.len(),
                info.unstaged.len(),
                info.untracked.len(),
                info.conflicted.len(),
            );
            if staged + unstaged + untracked + conflicted == 0 {
                text.push_str(" - working tree clean.");
            } else {
                text.push_str(&format!(" - {} staged, {} unstaged, {} untracked", staged, unstaged, untracked));
                if conflicted > 0 {
                    text.push_str(&format!(", {} conflicted", conflicted));
                }
                text.push('.');
            }
            if !info.warnings.is_empty() {
                text.push_str(&format!(
                    "\n  ({} git warning(s); see `freeloader resume` for details.)",
                    info.warnings.len()
                ));
            }
            text
        }
    }
}

/// The `freeloader status` report.
pub fn render_status(
    root: &Path,
    status: &ProjectStatus,
    last: Option<&CheckpointInfo>,
    git: &GitState,
) -> String {
    let mut lines = vec![format!("Project: {}", root.display()), String::new()];
    lines.extend(status_body(status));
    lines.push(String::new());
    match last {
        Some(info) => lines.push(format!("Last checkpoint: {}", checkpoint_summary(info))),
        None => lines.push(
            "No checkpoint saved yet. Save one with `freeloader checkpoint`.".to_string(),
        ),
    }
    lines.push(git_summary_line(git));
    lines.join("\n")
}

/// `freeloader task list`.
pub fn render_task_list(tasks: &[Task]) -> String {
    if tasks.is_empty() {
        return "No tasks yet. Create one with `freeloader task new \"...\"`.".to_string();
    }
    let mut lines = Vec::new();
    for task in tasks {
        let marker = if task.is_current { "*" } else { " " };
        lines.push(format!("{} {}", marker, task_line(task)));
    }
    lines.push(String::new());
    lines.push("* = current task".to_string());
    lines.join("\n")
}

/// `freeloader checkpoint list`.
pub fn render_checkpoint_list(items: &[CheckpointInfo]) -> String {
    if items.is_empty() {
        return "No checkpoints saved yet. Save one with `freeloader checkpoint`.".to_string();
    }
    let mut lines = vec!["Checkpoints (newest first):".to_string()];
    for info in items {
        lines.push(format!("  {}", checkpoint_summary(info)));
    }
    lines.join("\n")
}

/// `freeloader checkpoint show <id>`: a read-only view of a saved state.
pub fn render_checkpoint_detail(info: &CheckpointInfo, snapshot: &Snapshot) -> String {
    let status = ProjectStatus::from_state(snapshot);
    let mut lines = vec![
        format!("Checkpoint {}", checkpoint_summary(info)),
        "(read-only view; nothing was changed)".to_string(),
        String::new(),
    ];
    lines.extend(status_body(&status));
    lines.push(String::new());
    lines.push(format!(
        "Restore this state with: freeloader checkpoint restore {}",
        info.id
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_support::memory_db;
    use crate::state::{
        add_entry, add_subtask, create_task, load_state, set_subtask_status, set_task_status,
        EntryKind,
    };
    use std::path::PathBuf;

    fn sample_status() -> ProjectStatus {
        let mut conn = memory_db();
        create_task(&mut conn, "Build login", "OAuth flow", Source::User).unwrap();
        let s1 = add_subtask(&mut conn, "Schema", Source::User).unwrap();
        set_subtask_status(&mut conn, s1.id, Status::Done).unwrap();
        let s2 = add_subtask(&mut conn, "Routes", Source::AiSuggested).unwrap();
        set_subtask_status(&mut conn, s2.id, Status::ClaimedDone).unwrap();
        add_entry(&mut conn, EntryKind::Decision, "Use SQLite", Source::User).unwrap();
        add_entry(&mut conn, EntryKind::Issue, "Flaky test\nin CI", Source::AiSuggested).unwrap();
        add_entry(&mut conn, EntryKind::FailedApproach, "Global mutex", Source::User).unwrap();
        add_entry(&mut conn, EntryKind::NextAction, "Write the tests", Source::AiSuggested).unwrap();
        create_task(&mut conn, "Docs", "", Source::User).unwrap();
        ProjectStatus::from_state(&load_state(&conn).unwrap())
    }

    #[test]
    fn status_shows_ai_content_as_unverified() {
        let text = render_status(&PathBuf::from("proj"), &sample_status(), None, &GitState::NotARepo);
        assert!(text.contains("Project: proj"));
        assert!(text.contains("Current task: #1 Build login  [todo]"));
        assert!(text.contains("OAuth flow"));
        assert!(text.contains("Subtasks (1 of 2 done):"));
        assert!(text.contains("[x] #1 Schema"));
        assert!(text.contains("[?] #2 Routes  - claimed done, NOT verified  [AI suggestion - unconfirmed]"));
        assert!(text.contains("Next action: Write the tests  [AI suggestion - unconfirmed]"));
        assert!(text.contains("#1 Use SQLite"));
        assert!(text.contains("#2 Flaky test in CI  [AI suggestion - unconfirmed]"));
        assert!(text.contains("Global mutex"));
        assert!(text.contains("Other open tasks:"));
        assert!(text.contains("#2 Docs  [todo]"));
        assert!(text.contains("Needs your review:"));
        assert!(text.contains("3 AI-suggested item(s) are unconfirmed"));
        assert!(text.contains("1 completion claim(s) are NOT verified"));
        assert!(text.contains("No checkpoint saved yet"));
    }

    #[test]
    fn status_mentions_the_last_checkpoint() {
        let info = CheckpointInfo {
            id: 4,
            created_at: "2026-10-26T10:00:00Z".to_string(),
            message: "before refactor".to_string(),
            restored_from: Some(2),
        };
        let text = render_status(&PathBuf::from("p"), &sample_status(), Some(&info), &GitState::NotARepo);
        assert!(text.contains("Last checkpoint: #4 saved 2026-10-26T10:00:00Z - \"before refactor\" (restore of #2)"));
    }

    #[test]
    fn an_empty_project_gets_helpful_hints() {
        let conn = memory_db();
        let status = ProjectStatus::from_state(&load_state(&conn).unwrap());
        let text = render_status(&PathBuf::from("p"), &status, None, &GitState::NotARepo);
        assert!(text.contains("No current task. Create one with `freeloader task new"));
        assert!(!text.contains("Needs your review"));
    }

    #[test]
    fn a_task_marked_done_has_no_review_noise() {
        let mut conn = memory_db();
        let t = create_task(&mut conn, "Ship", "", Source::User).unwrap();
        set_task_status(&mut conn, t.id, Status::Done).unwrap();
        let status = ProjectStatus::from_state(&load_state(&conn).unwrap());
        let text = render_status(&PathBuf::from("p"), &status, None, &GitState::NotARepo);
        assert!(text.contains("[done]"));
        assert!(!text.contains("Needs your review"));
    }

    #[test]
    fn task_list_marks_the_current_task() {
        let mut conn = memory_db();
        create_task(&mut conn, "A", "", Source::User).unwrap();
        create_task(&mut conn, "B", "", Source::AiSuggested).unwrap();
        let text = render_task_list(&crate::state::list_tasks(&conn).unwrap());
        assert!(text.contains("* #1 A  [todo]"));
        assert!(text.contains("  #2 B  [todo]  [AI suggestion - unconfirmed]"));
        assert!(render_task_list(&[]).contains("No tasks yet"));
    }

    #[test]
    fn checkpoint_list_and_detail() {
        assert!(render_checkpoint_list(&[]).contains("No checkpoints saved yet"));
        let info = CheckpointInfo {
            id: 1,
            created_at: "2026-10-26T10:00:00Z".to_string(),
            message: String::new(),
            restored_from: None,
        };
        let list = render_checkpoint_list(&[info.clone()]);
        assert!(list.contains("#1 saved 2026-10-26T10:00:00Z"));

        let mut conn = memory_db();
        create_task(&mut conn, "A", "", Source::User).unwrap();
        let detail = render_checkpoint_detail(&info, &load_state(&conn).unwrap());
        assert!(detail.contains("read-only view"));
        assert!(detail.contains("Current task: #1 A"));
        assert!(detail.contains("freeloader checkpoint restore 1"));
    }

    // --- Git summary line ----------------------------------------------------

    use crate::git::{ChangeEntry, GitInfo};

    fn blank_git_info() -> GitInfo {
        GitInfo {
            branch: BranchState::Named("main".to_string()),
            ahead: None,
            behind: None,
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
            conflicted: Vec::new(),
            staged_stat: None,
            unstaged_stat: None,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn status_reports_not_a_repo_plainly() {
        let text = render_status(&PathBuf::from("p"), &sample_status(), None, &GitState::NotARepo);
        assert!(text.contains("Git: not a Git repository."));
    }

    #[test]
    fn status_distinguishes_repo_error_from_not_a_repo() {
        let text = render_status(
            &PathBuf::from("p"),
            &sample_status(),
            None,
            &GitState::RepoError("permission denied".to_string()),
        );
        assert!(text.contains("Git: a repository was found but could not be read (permission denied)."));
        assert!(!text.contains("not a Git repository"));
    }

    #[test]
    fn status_shows_a_clean_repo_concisely() {
        let text = render_status(
            &PathBuf::from("p"),
            &sample_status(),
            None,
            &GitState::Present(blank_git_info()),
        );
        assert!(text.contains("Git: branch main - working tree clean."));
    }

    #[test]
    fn status_shows_dirty_counts_and_ahead_behind() {
        let mut info = blank_git_info();
        info.ahead = Some(2);
        info.behind = Some(1);
        info.staged = vec![ChangeEntry { path: "a.rs".to_string(), orig_path: None }];
        info.unstaged = vec![ChangeEntry { path: "b.rs".to_string(), orig_path: None }];
        info.untracked = vec!["c.rs".to_string()];
        let text = render_status(&PathBuf::from("p"), &sample_status(), None, &GitState::Present(info));
        assert!(text.contains("Git: branch main (ahead 2, behind 1) - 1 staged, 1 unstaged, 1 untracked."));
    }

    #[test]
    fn status_surfaces_the_warning_count_without_the_full_detail() {
        let mut info = blank_git_info();
        info.warnings = vec!["`git status` failed: fatal: x".to_string()];
        let text = render_status(&PathBuf::from("p"), &sample_status(), None, &GitState::Present(info));
        assert!(text.contains("1 git warning(s)"));
        assert!(text.contains("freeloader resume"));
    }
}
