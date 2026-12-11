//! `freeloader resume`: turn the locally saved project state into a continuation prompt.
//!
//! Everything here works from data the user recorded; no AI is involved and nothing is
//! invented. It is read-only: it never changes tasks, entries or checkpoints.
//!
//! Provenance rules (they reuse the Slice 2 semantics, there is no second system):
//! * "Done" means only what the user marked done. `claimed_done` is always "NOT verified".
//! * Only confirmed decisions are "accepted". Unconfirmed AI suggestions are listed under
//!   "Not yet accepted" and are never presented as facts or decisions.
//! * Every item appears once. Priority: claimed-done, then unconfirmed, then its normal list.
//! * The prompt contains no absolute paths: it is meant to be pasted outside this machine.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use rusqlite::Connection;

use crate::capture::{self, CaptureResult};
use crate::checkpoint::{self, CheckpointInfo};
use crate::config::{write_new_file, Config};
use crate::discover;
use crate::error::{DbContext, Error, Result};
use crate::git::{self, BranchState, ChangeEntry, DiffStat, GitState};
use crate::project::{self, ProjectPaths};
use crate::state::{self, Entry, EntryKind, Snapshot, Source, Status, Subtask, Task};

/// Items longer than this are clipped (with a visible marker).
pub const MAX_ITEM_CHARS: usize = 240;
/// Most items shown in any one list.
pub const MAX_LIST_ITEMS: usize = 8;
/// Most accepted decisions shown (the newest ones).
pub const MAX_DECISIONS: usize = 15;
/// Most completed "other" tasks shown (the newest ones).
pub const MAX_DONE_TASKS: usize = 5;

pub const H_OBJECTIVE: &str = "Current objective";
pub const H_PROGRESS: &str = "Progress on the current objective";
pub const H_OTHER: &str = "Other tasks";
pub const H_DECISIONS: &str = "Accepted decisions (treat these as constraints)";
pub const H_ISSUES: &str = "Known issues (open)";
pub const H_FAILED: &str = "Failed approaches (do not repeat)";
pub const H_NEXT: &str = "Next action";
pub const H_UNACCEPTED: &str = "Not yet accepted: AI suggestions (not facts, not decisions)";
pub const H_NOT_RECORDED: &str = "Not recorded";
pub const H_VERIFY: &str = "Verification status";
pub const H_CHECKPOINT: &str = "Last checkpoint";
pub const H_GIT: &str = "Git state";
pub const H_CONTINUE: &str = "How to continue";

/// Most changed-file paths shown per Git list (staged / unstaged / untracked /
/// conflicted) and per `diff --stat` summary. Reuses the same bound as every other
/// list in this prompt so Git output cannot blow up the prompt size.
pub const MAX_GIT_LIST_ITEMS: usize = MAX_LIST_ITEMS;

/// What is known about the newest checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointNote {
    /// No checkpoint has ever been saved.
    NoneSaved,
    /// The newest checkpoint, and whether the working state still equals it.
    Latest {
        info: CheckpointInfo,
        unchanged_since: bool,
    },
    /// The newest checkpoint exists but its snapshot could not be read.
    Unreadable {
        id: i64,
        saved_at: String,
        reason: String,
    },
}

/// Everything needed to build the prompt. Holds no absolute paths (captured file
/// paths are relative to the project root).
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeInput {
    pub project_name: String,
    pub ecosystems: Vec<String>,
    pub generated_at: String,
    pub state: Snapshot,
    pub checkpoint: CheckpointNote,
    pub git: GitState,
    /// Files and structure *observed on disk* (Slice 4B). Kept separate from
    /// `state`, which is what the user recorded: the prompt labels the two
    /// differently and never merges them.
    pub project_context: CaptureResult,
}

impl ResumeInput {
    /// True when nothing at all has been recorded yet.
    pub fn is_blank(&self) -> bool {
        self.state.tasks.is_empty() && self.state.entries.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Gathering (read-only)
// ---------------------------------------------------------------------------

fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or("").to_string()
}

/// Read the saved state, the project identity and the newest checkpoint.
///
/// A damaged or missing newest checkpoint degrades to [`CheckpointNote::Unreadable`];
/// a database that cannot be read at all is an error.
pub fn gather(conn: &Connection, root: &Path) -> Result<ResumeInput> {
    let paths = ProjectPaths::new(root);
    let (project_name, ecosystems) = match Config::load(&paths.config_file) {
        Ok(config) => (config.project.name, config.project.detected),
        Err(_) => {
            let meta = project::detect(root);
            (meta.name, meta.ecosystems)
        }
    };

    let state = state::load_state(conn)?;

    let checkpoint = match checkpoint::latest(conn)? {
        None => CheckpointNote::NoneSaved,
        Some(info) => match checkpoint::load(conn, info.id) {
            Ok((_, snapshot)) => {
                let unchanged_since = snapshot == state;
                CheckpointNote::Latest {
                    info,
                    unchanged_since,
                }
            }
            Err(Error::Invalid(message)) | Err(Error::NotFound(message)) => {
                CheckpointNote::Unreadable {
                    id: info.id,
                    saved_at: info.created_at,
                    reason: first_line(&message),
                }
            }
            Err(other) => return Err(other),
        },
    };

    let generated_at: String = conn
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
            [],
            |row| row.get(0),
        )
        .db_ctx("could not read the clock")?;

    let git = git::gather(root);

    // Best-effort and infallible: discovery and capture turn anything missing,
    // unreadable or unsuitable into a note, never an error, so project files
    // can never stop a resume prompt from being generated.
    let project_context = capture::capture(root, &discover::discover(root));

    Ok(ResumeInput {
        project_name,
        ecosystems,
        generated_at,
        state,
        checkpoint,
        git,
        project_context,
    })
}

// ---------------------------------------------------------------------------
// Export (never overwrites)
// ---------------------------------------------------------------------------

fn already_exists(path: &Path) -> Error {
    Error::Invalid(format!(
        "{} already exists, so it was not overwritten.\n  \
         Choose a different file name, or move or delete the existing file yourself and run the command again.",
        path.display()
    ))
}

/// Write the prompt to a NEW file. An existing file, folder or link at `path` is an error.
pub fn export_prompt(path: &Path, prompt: &str) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(Error::Invalid(
            "The output path is empty.\n  Give a file name, for example: freeloader resume --out resume.txt"
                .to_string(),
        ));
    }
    if fs::symlink_metadata(path).is_ok() {
        return Err(already_exists(path));
    }
    match write_new_file(path, prompt.as_bytes()) {
        Ok(()) => Ok(()),
        Err(err) => Err(match err.kind() {
            io::ErrorKind::AlreadyExists => already_exists(path),
            io::ErrorKind::NotFound => Error::Invalid(format!(
                "Could not create {}: the folder does not exist.\n  \
                 Create the folder first, or choose a path in an existing folder.",
                path.display()
            )),
            io::ErrorKind::PermissionDenied => Error::Invalid(format!(
                "Could not create {}: permission denied.\n  Choose a location you can write to.",
                path.display()
            )),
            _ => Error::Io {
                context: format!("could not write {}", path.display()),
                source: err,
            },
        }),
    }
}

// ---------------------------------------------------------------------------
// Prompt building (pure)
// ---------------------------------------------------------------------------

/// Collapse whitespace to a single line and clip with a visible marker.
fn clip(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<&str>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let cut: String = flat.chars().take(max_chars).collect();
    format!("{} [...truncated]", cut.trim_end())
}

fn tag(source: Source, confirmed: bool) -> &'static str {
    match (source, confirmed) {
        (Source::User, _) => "",
        (Source::AiSuggested, false) => " [AI suggestion, NOT confirmed by me]",
        (Source::AiSuggested, true) => " [suggested by an AI; I confirmed it]",
    }
}

fn status_text(status: Status) -> &'static str {
    match status {
        Status::Todo => "todo",
        Status::InProgress => "in progress",
        Status::Blocked => "blocked",
        Status::ClaimedDone => "CLAIMED DONE BY AN AI - NOT VERIFIED",
        Status::Done => "done (marked done by me)",
        Status::Abandoned => "abandoned",
    }
}

fn heading(out: &mut Vec<String>, title: &str) {
    out.push(String::new());
    out.push(format!("## {}", title));
}

/// Bullets with an overflow note, without a label (the section heading already names them).
fn push_bullets(out: &mut Vec<String>, items: &[String], cap: usize) {
    for item in items.iter().take(cap) {
        out.push(format!("- {}", item));
    }
    if items.len() > cap {
        out.push(format!("- ({} more not shown)", items.len() - cap));
    }
}

fn push_list(out: &mut Vec<String>, label: &str, items: &[String], cap: usize) {
    if items.is_empty() {
        return;
    }
    out.push(format!("{}:", label));
    push_bullets(out, items, cap);
}

/// Entries for the current task, project-wide entries, and entries whose task no longer exists.
fn in_scope(entry: &Entry, current_id: Option<i64>, task_ids: &HashSet<i64>) -> bool {
    match entry.task_id {
        None => true,
        Some(id) => Some(id) == current_id || !task_ids.contains(&id),
    }
}

fn of_kind<'a>(entries: &[&'a Entry], kind: EntryKind) -> Vec<&'a Entry> {
    entries.iter().filter(|e| e.kind == kind).copied().collect()
}

fn entry_key(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ")
        .to_lowercase()
}

/// Drop entries whose text repeats an earlier one. Confirmed entries win over unconfirmed
/// duplicates, so an accepted note is never hidden behind (or repeated as) an AI copy.
fn dedupe<'a>(entries: &[&'a Entry]) -> Vec<&'a Entry> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut keep: HashSet<i64> = HashSet::new();
    for want_confirmed in [true, false] {
        for entry in entries.iter().filter(|e| e.confirmed == want_confirmed) {
            if seen.insert(entry_key(&entry.text)) {
                keep.insert(entry.id);
            }
        }
    }
    entries
        .iter()
        .filter(|e| keep.contains(&e.id))
        .copied()
        .collect()
}

fn split_confirmed<'a>(entries: Vec<&'a Entry>) -> (Vec<&'a Entry>, Vec<&'a Entry>) {
    entries.into_iter().partition(|e| e.confirmed)
}

fn entry_line(entry: &Entry) -> String {
    format!(
        "#{} {}{}",
        entry.id,
        clip(&entry.text, MAX_ITEM_CHARS),
        tag(entry.source, entry.confirmed)
    )
}

fn push_progress(out: &mut Vec<String>, state: &Snapshot, task: &Task) {
    heading(out, H_PROGRESS);
    let subtasks: Vec<&Subtask> = state
        .subtasks
        .iter()
        .filter(|s| s.task_id == task.id)
        .collect();
    if subtasks.is_empty() {
        out.push("No subtasks are recorded for this task.".to_string());
        return;
    }

    let mut done = Vec::new();
    let mut claimed = Vec::new();
    let mut in_progress = Vec::new();
    let mut remaining = Vec::new();
    let mut blocked = Vec::new();
    let mut abandoned = 0usize;
    for s in &subtasks {
        let line = format!("#{} {}", s.id, clip(&s.title, MAX_ITEM_CHARS));
        match s.status {
            Status::Abandoned => abandoned += 1,
            Status::Done => done.push(line),
            Status::ClaimedDone => {
                if s.confirmed {
                    claimed.push(line);
                } else {
                    claimed.push(format!(
                        "{} (this item is also an unconfirmed AI suggestion)",
                        line
                    ));
                }
            }
            // Unconfirmed AI subtasks are listed once, under "Not yet accepted".
            _ if !s.confirmed => {}
            Status::InProgress => in_progress.push(line),
            Status::Todo => remaining.push(line),
            Status::Blocked => blocked.push(line),
        }
    }

    let nothing_to_report = done.is_empty()
        && claimed.is_empty()
        && in_progress.is_empty()
        && remaining.is_empty()
        && blocked.is_empty();
    if nothing_to_report {
        out.push("No confirmed, active subtasks are recorded for this task.".to_string());
    }
    done.reverse(); // newest first, so the cap keeps the most recent
    push_list(out, "Marked done by me", &done, MAX_LIST_ITEMS);
    push_list(
        out,
        "Claimed done by an AI - NOT verified",
        &claimed,
        MAX_LIST_ITEMS,
    );
    push_list(out, "In progress", &in_progress, MAX_LIST_ITEMS);
    push_list(out, "Remaining", &remaining, MAX_LIST_ITEMS);
    push_list(out, "Blocked", &blocked, MAX_LIST_ITEMS);
    if abandoned > 0 {
        out.push(format!("({} abandoned subtask(s) omitted)", abandoned));
    }
}

fn push_other_tasks(out: &mut Vec<String>, state: &Snapshot, current_id: Option<i64>) {
    let mut done = Vec::new();
    let mut claimed = Vec::new();
    let mut open = Vec::new();
    for t in state.tasks.iter().filter(|t| Some(t.id) != current_id) {
        let line = format!("#{} {}", t.id, clip(&t.title, MAX_ITEM_CHARS));
        match t.status {
            Status::Abandoned => {}
            Status::Done => done.push(line),
            Status::ClaimedDone => {
                if t.confirmed {
                    claimed.push(line);
                } else {
                    claimed.push(format!("{} (also an unconfirmed AI suggestion)", line));
                }
            }
            // Unconfirmed AI tasks are listed once, under "Not yet accepted".
            _ if !t.confirmed => {}
            Status::InProgress => open.push(format!("{} (in progress)", line)),
            Status::Todo => open.push(format!("{} (todo)", line)),
            Status::Blocked => open.push(format!("{} (blocked)", line)),
        }
    }
    if done.is_empty() && claimed.is_empty() && open.is_empty() {
        return;
    }
    heading(out, H_OTHER);
    done.reverse();
    push_list(out, "Completed (marked done by me)", &done, MAX_DONE_TASKS);
    push_list(
        out,
        "Claimed done by an AI - NOT verified",
        &claimed,
        MAX_LIST_ITEMS,
    );
    push_list(out, "Open", &open, MAX_LIST_ITEMS);
}

fn push_next_action(out: &mut Vec<String>, state: &Snapshot, current: Option<&Task>) {
    heading(out, H_NEXT);
    let task = match current {
        Some(task) => task,
        None => {
            out.push("None recorded (there is no current task).".to_string());
            return;
        }
    };
    let nexts: Vec<&Entry> = state
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::NextAction && e.task_id == Some(task.id))
        .collect();
    if nexts.is_empty() {
        out.push("None recorded.".to_string());
        return;
    }
    let confirmed = nexts
        .iter()
        .filter(|e| e.confirmed)
        .max_by_key(|e| e.id)
        .copied();
    let newest = nexts.iter().max_by_key(|e| e.id).copied();

    match confirmed {
        Some(e) => out.push(format!(
            "{}{}",
            clip(&e.text, MAX_ITEM_CHARS),
            tag(e.source, e.confirmed)
        )),
        None => out.push("No confirmed next action is recorded.".to_string()),
    }
    if let Some(n) = newest {
        let newer_than_confirmed = match confirmed {
            Some(c) => n.id > c.id,
            None => true,
        };
        if !n.confirmed && newer_than_confirmed {
            out.push(format!(
                "Suggested by an AI (NOT confirmed by me): {}",
                clip(&n.text, MAX_ITEM_CHARS)
            ));
        }
    }
}

fn push_checkpoint(out: &mut Vec<String>, note: &CheckpointNote) {
    heading(out, H_CHECKPOINT);
    match note {
        CheckpointNote::NoneSaved => {
            out.push("None saved, so there is no saved snapshot to compare with.".to_string());
        }
        CheckpointNote::Latest {
            info,
            unchanged_since,
        } => {
            let mut line = format!("#{} saved {}", info.id, info.created_at);
            if !info.message.is_empty() {
                line.push_str(&format!(" - \"{}\"", clip(&info.message, MAX_ITEM_CHARS)));
            }
            if let Some(from) = info.restored_from {
                line.push_str(&format!(" (a restore of #{})", from));
            }
            line.push('.');
            out.push(line);
            if *unchanged_since {
                out.push("The notes above have not changed since this checkpoint.".to_string());
            } else {
                out.push(
                    "The notes above HAVE changed since this checkpoint; the checkpoint itself is older."
                        .to_string(),
                );
            }
        }
        CheckpointNote::Unreadable {
            id,
            saved_at,
            reason,
        } => {
            out.push(format!(
                "#{} saved {} could not be read ({}). Treat checkpoint information as UNKNOWN.",
                id,
                saved_at,
                clip(reason, MAX_ITEM_CHARS)
            ));
        }
    }
}

// --- Sensitive-path withholding ---------------------------------------------
//
// FREELOADER prints Git-reported filenames in its own output (`resume`, and
// counts in `status`). Some filenames commonly hold secrets - an API key in
// `.env`, a private key, cloud credentials - and Git reports them exactly like
// any other changed file. The functions below keep such names out of rendered
// output while still counting them accurately, so a reader can see *that*
// something sensitive changed without FREELOADER itself repeating the name.
//
// This is a best-effort, filename-only heuristic. FREELOADER never reads file
// contents to look for secrets, and this list does not claim to be exhaustive -
// it catches common, well-known patterns (env files, private keys, credential
// files, and a short list of directories that conventionally hold secrets).

const SENSITIVE_DIRS: &[&str] =
    &[".ssh", ".aws", ".gnupg", ".gpg", ".kube", "secrets", ".secrets", ".freeloader"];

const SENSITIVE_NAMES: &[&str] = &[
    ".env",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".git-credentials",
    "credentials",
    "credentials.json",
    "secrets.json",
    "secrets.yml",
    "secrets.yaml",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
];

const SENSITIVE_SUFFIXES: &[&str] = &[
    ".pem",
    ".key",
    ".ppk",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".secret",
    "_rsa",
    "_dsa",
    "_ecdsa",
    "_ed25519",
];

/// Whether a bare directory name (no separators - just the name itself, as
/// `std::fs::DirEntry::file_name` would give it) is one conventionally used to
/// store secrets or credentials. Case-insensitive. This is the single
/// definition `is_sensitive_path` (below) and [`crate::exclude`]'s directory
/// exclusion both build on, so there is one list of sensitive directory names
/// for the whole crate rather than one per feature.
pub(crate) fn is_sensitive_dir_name(name: &str) -> bool {
    SENSITIVE_DIRS.contains(&name.to_lowercase().as_str())
}

/// Whether a bare file name's stem (the part before its first `.`) is exactly
/// `credentials` or `secrets`, whatever extension (if any) follows - so
/// `credentials.json`, `credentials.yaml`, `secrets.toml` and bare `secrets`
/// all match, but a name that merely starts with or contains those words,
/// like `secrets_module.rs` or `credentialsmanager.py`, does not.
fn is_credentials_or_secrets_name(base_lower: &str) -> bool {
    let stem = base_lower.split('.').next().unwrap_or(base_lower);
    stem == "credentials" || stem == "secrets"
}

/// Whether `path` looks like it names a file that commonly holds secrets:
/// `.env`/`.env.*`, a recognized private-key or credential filename (including
/// any `credentials.*`/`secrets.*` variant - see
/// [`is_credentials_or_secrets_name`]), or any path inside a directory
/// conventionally used to store secrets (see [`is_sensitive_dir_name`]).
/// Case-insensitive, and normalizes `\` to `/` first so a Windows-style path is
/// matched the same way as a POSIX one.
pub(crate) fn is_sensitive_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();
    let (base, dirs) = match parts.split_last() {
        Some(split) => split,
        None => return false,
    };
    let base_lower = base.to_lowercase();

    if dirs.iter().any(|d| is_sensitive_dir_name(d)) {
        return true;
    }
    if SENSITIVE_NAMES.contains(&base_lower.as_str())
        || base_lower.starts_with(".env.")
        || is_credentials_or_secrets_name(&base_lower)
    {
        return true;
    }
    SENSITIVE_SUFFIXES.iter().any(|suffix| base_lower.ends_with(suffix))
}

/// A rename/copy is withheld entirely - never showing just the new or just the
/// old name - if *either* side looks sensitive, so a rename can't be used to
/// smuggle a sensitive path past the filter on its other side.
fn entry_is_sensitive(entry: &ChangeEntry) -> bool {
    is_sensitive_path(&entry.path)
        || entry.orig_path.as_deref().map(is_sensitive_path).unwrap_or(false)
}

/// Like [`push_list`], but any item that would reveal a sensitive path is left
/// out of `visible` before this is ever called; `withheld` is reported by count
/// only, after the cap note, never by name.
fn push_withholding_list(
    out: &mut Vec<String>,
    label: &str,
    visible: &[String],
    withheld: usize,
    cap: usize,
) {
    if visible.is_empty() && withheld == 0 {
        return;
    }
    out.push(format!("{}:", label));
    push_bullets(out, visible, cap);
    if withheld > 0 {
        out.push(format!(
            "- ({} file(s) withheld: filename may contain sensitive data)",
            withheld
        ));
    }
}

/// Plain paths (untracked / conflicted), split into lines safe to print and a
/// count of paths withheld by [`is_sensitive_path`].
fn partition_paths(paths: &[String]) -> (Vec<String>, usize) {
    let mut visible = Vec::new();
    let mut withheld = 0;
    for p in paths {
        if is_sensitive_path(p) {
            withheld += 1;
        } else {
            visible.push(clip(p, MAX_ITEM_CHARS));
        }
    }
    (visible, withheld)
}

// --- Rendering ---------------------------------------------------------------

/// One line per changed file, renames shown as "new (renamed from old)". Never
/// includes diff content - only the path(s) Git itself reported - and never a
/// sensitive path on either side of a rename (see [`entry_is_sensitive`]).
fn git_change_lines(entries: &[ChangeEntry]) -> (Vec<String>, usize) {
    let mut visible = Vec::new();
    let mut withheld = 0;
    for e in entries {
        if entry_is_sensitive(e) {
            withheld += 1;
            continue;
        }
        let line = match &e.orig_path {
            Some(orig) => format!("{} (renamed from {})", e.path, orig),
            None => e.path.clone(),
        };
        visible.push(clip(&line, MAX_ITEM_CHARS));
    }
    (visible, withheld)
}

/// Whether the path portion of one `git diff --stat` line - handling both the
/// plain `path | N ++--` form and the rename forms `{old => new} | N ++--` /
/// `old => new | N ++--` - matches [`is_sensitive_path`] on either side.
fn diff_stat_line_is_sensitive(line: &str) -> bool {
    let path_part = match line.find('|') {
        Some(idx) => &line[..idx],
        None => line,
    };
    let cleaned = path_part.replace(['{', '}'], "");
    cleaned
        .split("=>")
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .any(is_sensitive_path)
}

/// `git diff --stat` file lines, split into ones safe to show and a count
/// withheld because [`diff_stat_line_is_sensitive`] matched.
fn partition_diff_stat_lines(lines: &[String]) -> (Vec<String>, usize) {
    let mut visible = Vec::new();
    let mut withheld = 0;
    for line in lines {
        if diff_stat_line_is_sensitive(line) {
            withheld += 1;
        } else {
            visible.push(clip(line, MAX_ITEM_CHARS));
        }
    }
    (visible, withheld)
}

/// A `diff --stat` summary: capped per-file lines plus the one-line totals. Never
/// the diff body - `--stat` output does not contain one - and never a sensitive
/// filename (see [`partition_diff_stat_lines`]).
fn push_diff_stat(out: &mut Vec<String>, label: &str, stat: &Option<DiffStat>) {
    let stat = match stat {
        Some(stat) => stat,
        None => return,
    };
    let (visible, withheld) = partition_diff_stat_lines(&stat.file_lines);
    if visible.is_empty() && withheld == 0 && stat.summary.is_none() {
        return;
    }
    out.push(format!("{}:", label));
    push_bullets(out, &visible, MAX_GIT_LIST_ITEMS);
    if withheld > 0 {
        out.push(format!(
            "- ({} file(s) withheld: filename may contain sensitive data)",
            withheld
        ));
    }
    if let Some(summary) = &stat.summary {
        out.push(format!("  ({})", clip(summary.trim(), MAX_ITEM_CHARS)));
    }
}

fn push_git(out: &mut Vec<String>, state: &GitState) {
    heading(out, H_GIT);
    match state {
        GitState::Unavailable(reason) => {
            out.push(format!(
                "Git could not be inspected: {}.",
                clip(reason, MAX_ITEM_CHARS)
            ));
        }
        GitState::NotARepo => {
            out.push("This project is not inside a Git repository.".to_string());
        }
        GitState::RepoError(reason) => {
            out.push(format!(
                "A Git repository was found, but it could not be read ({}). Treat Git state as UNKNOWN.",
                clip(reason, MAX_ITEM_CHARS)
            ));
        }
        GitState::Unexpected(reason) => {
            out.push(format!(
                "Git produced output FREELOADER did not recognize ({}). Treat Git state as UNKNOWN.",
                clip(reason, MAX_ITEM_CHARS)
            ));
        }
        GitState::Present(info) => {
            let branch_line = match &info.branch {
                BranchState::Named(name) => format!("Branch: {}", clip(name, MAX_ITEM_CHARS)),
                BranchState::Detached => "Branch: detached HEAD".to_string(),
                BranchState::Unknown(reason) => {
                    format!("Branch: UNKNOWN ({})", clip(reason, MAX_ITEM_CHARS))
                }
            };
            out.push(branch_line);
            match (info.ahead, info.behind) {
                (Some(a), Some(b)) => {
                    out.push(format!("Ahead {} / behind {} commit(s) versus upstream.", a, b))
                }
                (Some(a), None) => out.push(format!("Ahead {} commit(s) versus upstream.", a)),
                (None, Some(b)) => out.push(format!("Behind {} commit(s) versus upstream.", b)),
                (None, None) => {}
            }

            let (staged, staged_withheld) = git_change_lines(&info.staged);
            push_withholding_list(out, "Staged changes", &staged, staged_withheld, MAX_GIT_LIST_ITEMS);
            let (unstaged, unstaged_withheld) = git_change_lines(&info.unstaged);
            push_withholding_list(
                out,
                "Unstaged changes",
                &unstaged,
                unstaged_withheld,
                MAX_GIT_LIST_ITEMS,
            );
            let (untracked, untracked_withheld) = partition_paths(&info.untracked);
            push_withholding_list(
                out,
                "Untracked files",
                &untracked,
                untracked_withheld,
                MAX_GIT_LIST_ITEMS,
            );
            let (conflicted, conflicted_withheld) = partition_paths(&info.conflicted);
            push_withholding_list(
                out,
                "Conflicted files (a merge or rebase is in progress)",
                &conflicted,
                conflicted_withheld,
                MAX_GIT_LIST_ITEMS,
            );

            push_diff_stat(out, "Staged change summary", &info.staged_stat);
            push_diff_stat(out, "Unstaged change summary", &info.unstaged_stat);

            if info.staged.is_empty()
                && info.unstaged.is_empty()
                && info.untracked.is_empty()
                && info.conflicted.is_empty()
            {
                out.push("Working tree is clean.".to_string());
            }

            if !info.warnings.is_empty() {
                let warnings: Vec<String> =
                    info.warnings.iter().map(|w| clip(w, MAX_ITEM_CHARS)).collect();
                push_list(
                    out,
                    "Git warnings (some information above may be incomplete)",
                    &warnings,
                    MAX_GIT_LIST_ITEMS,
                );
            }
        }
    }
}

/// Build the continuation prompt. Pure: the same input always gives the same text.
pub fn build_prompt(input: &ResumeInput) -> String {
    let state = &input.state;
    let current = state.tasks.iter().find(|t| t.is_current);
    let current_id = current.map(|t| t.id);
    let task_ids: HashSet<i64> = state.tasks.iter().map(|t| t.id).collect();
    let scoped: Vec<&Entry> = state
        .entries
        .iter()
        .filter(|e| in_scope(e, current_id, &task_ids))
        .collect();

    let mut out: Vec<String> = Vec::new();

    // Header and ground rules.
    out.push(format!(
        "# Resume prompt: {}",
        clip(&input.project_name, 80)
    ));
    // `git` is detected alongside real project types, but a repository is not a
    // kind of project: listing it would only mislead.
    let project_types: Vec<&str> = input
        .ecosystems
        .iter()
        .map(String::as_str)
        .filter(|e| *e != "git")
        .collect();
    if !project_types.is_empty() {
        out.push(format!("Detected project type: {}", project_types.join(", ")));
    }
    out.push(format!(
        "Generated {} by FREELOADER from notes saved on my computer. No AI wrote this summary.",
        input.generated_at
    ));
    out.push(String::new());
    out.push(
        "I am continuing a software project after an interrupted AI session. This summary is the \
         only source of truth you have, and it may be incomplete. Anything marked UNVERIFIED, \
         NOT confirmed, NOT verified or UNKNOWN is not a fact. Do not claim that work is finished \
         or that tests pass unless I show you evidence."
            .to_string(),
    );

    // Current objective.
    heading(&mut out, H_OBJECTIVE);
    match current {
        None => {
            if state.tasks.is_empty() {
                out.push("No current objective is recorded (no tasks exist yet).".to_string());
            } else {
                out.push(
                    "No current objective is recorded (tasks exist, but none is selected as current)."
                        .to_string(),
                );
            }
        }
        Some(task) => {
            out.push(format!(
                "#{} {} - status: {}{}",
                task.id,
                clip(&task.title, MAX_ITEM_CHARS),
                status_text(task.status),
                tag(task.source, task.confirmed)
            ));
            if !task.description.is_empty() {
                out.push(format!(
                    "Description: {}",
                    clip(&task.description, MAX_ITEM_CHARS)
                ));
            }
        }
    }

    if let Some(task) = current {
        push_progress(&mut out, state, task);
    }
    push_other_tasks(&mut out, state, current_id);

    // Entries: split into accepted and not-yet-accepted, once.
    let (accepted_decisions, unaccepted_decisions) =
        split_confirmed(dedupe(&of_kind(&scoped, EntryKind::Decision)));

    let open_issues: Vec<&Entry> = of_kind(&scoped, EntryKind::Issue)
        .into_iter()
        .filter(|e| !e.resolved)
        .collect();
    let (accepted_issues, unaccepted_issues) = split_confirmed(dedupe(&open_issues));

    let (accepted_failed, unaccepted_failed) =
        split_confirmed(dedupe(&of_kind(&scoped, EntryKind::FailedApproach)));

    if !accepted_decisions.is_empty() {
        heading(&mut out, H_DECISIONS);
        let hidden = accepted_decisions.len().saturating_sub(MAX_DECISIONS);
        for entry in &accepted_decisions[hidden..] {
            out.push(format!("- {}", entry_line(entry)));
        }
        if hidden > 0 {
            out.push(format!("- ({} older decision(s) not shown)", hidden));
        }
    }
    if !accepted_issues.is_empty() {
        heading(&mut out, H_ISSUES);
        let lines: Vec<String> = accepted_issues.iter().map(|e| entry_line(e)).collect();
        push_bullets(&mut out, &lines, MAX_LIST_ITEMS);
    }
    if !accepted_failed.is_empty() {
        heading(&mut out, H_FAILED);
        let lines: Vec<String> = accepted_failed.iter().map(|e| entry_line(e)).collect();
        push_bullets(&mut out, &lines, MAX_LIST_ITEMS);
    }

    push_next_action(&mut out, state, current);

    // Everything an AI proposed that I have not confirmed, listed once.
    let mut unaccepted: Vec<String> = Vec::new();
    for t in state.tasks.iter() {
        let proposed = Some(t.id) != current_id
            && !t.confirmed
            && matches!(
                t.status,
                Status::Todo | Status::InProgress | Status::Blocked
            );
        if proposed {
            unaccepted.push(format!("task #{}: {}", t.id, clip(&t.title, MAX_ITEM_CHARS)));
        }
    }
    if let Some(task) = current {
        for s in state.subtasks.iter().filter(|s| s.task_id == task.id) {
            let proposed = !s.confirmed
                && matches!(
                    s.status,
                    Status::Todo | Status::InProgress | Status::Blocked
                );
            if proposed {
                unaccepted.push(format!(
                    "subtask #{}: {}",
                    s.id,
                    clip(&s.title, MAX_ITEM_CHARS)
                ));
            }
        }
    }
    for (label, entries) in [
        ("decision", &unaccepted_decisions),
        ("issue", &unaccepted_issues),
        ("failed approach", &unaccepted_failed),
    ] {
        for e in entries.iter() {
            unaccepted.push(format!(
                "{} #{}: {}",
                label,
                e.id,
                clip(&e.text, MAX_ITEM_CHARS)
            ));
        }
    }
    if !unaccepted.is_empty() {
        heading(&mut out, H_UNACCEPTED);
        out.push("Ignore these unless I confirm them:".to_string());
        for item in unaccepted.iter().take(MAX_LIST_ITEMS) {
            out.push(format!("- {}", item));
        }
        if unaccepted.len() > MAX_LIST_ITEMS {
            out.push(format!(
                "- ({} more not shown)",
                unaccepted.len() - MAX_LIST_ITEMS
            ));
        }
    }

    // Say plainly what is missing instead of leaving it out silently.
    let mut missing: Vec<&str> = Vec::new();
    if accepted_decisions.is_empty() {
        missing.push("accepted decisions");
    }
    if accepted_issues.is_empty() {
        missing.push("known issues");
    }
    if accepted_failed.is_empty() {
        missing.push("failed approaches");
    }
    if !missing.is_empty() {
        heading(&mut out, H_NOT_RECORDED);
        out.push(format!(
            "Nothing is recorded for: {}. That does not mean there are none; ask me if it matters.",
            missing.join(", ")
        ));
    }

    // Verification status: counts only, so no item is repeated.
    let tasks_done = state
        .tasks
        .iter()
        .filter(|t| t.status == Status::Done)
        .count();
    let subtasks_done = state
        .subtasks
        .iter()
        .filter(|s| s.status == Status::Done)
        .count();
    let claims = state
        .tasks
        .iter()
        .filter(|t| t.status == Status::ClaimedDone)
        .count()
        + state
            .subtasks
            .iter()
            .filter(|s| s.status == Status::ClaimedDone)
            .count();
    heading(&mut out, H_VERIFY);
    out.push(format!(
        "- Complete, marked done by me: {} task(s), {} subtask(s).",
        tasks_done, subtasks_done
    ));
    if claims > 0 {
        out.push(format!(
            "- NOT verified: {} completion claim(s) made by an AI. Do not treat them as finished.",
            claims
        ));
    } else {
        out.push("- No unverified completion claims are recorded.".to_string());
    }
    out.push(
        "- Tests: FREELOADER does not record test results, so test status is UNKNOWN. Do not assume the tests pass."
            .to_string(),
    );

    push_checkpoint(&mut out, &input.checkpoint);
    push_git(&mut out, &input.git);
    // Observed from disk, not recorded by me: its own section, clearly labelled,
    // and empty (no section at all) when there is nothing useful to say.
    out.extend(capture::render_lines(&input.project_context));

    heading(&mut out, H_CONTINUE);
    out.push(
        "1. Briefly restate your understanding and list anything you need from me.".to_string(),
    );
    out.push(
        "2. Do not reopen accepted decisions or repeat failed approaches without telling me why."
            .to_string(),
    );
    out.push(
        "3. Work on the next action one step at a time, and tell me exactly how to verify each step."
            .to_string(),
    );

    let mut text = out.join("\n");
    text.push('\n');
    text
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::state::test_support::memory_db;
    use crate::state::{
        add_entry, add_subtask, confirm, create_task, load_state, set_subtask_status,
        set_task_status, ItemKind,
    };
    use tempfile::tempdir;

    fn input(conn: &Connection, checkpoint: CheckpointNote) -> ResumeInput {
        ResumeInput {
            project_name: "demo-app".to_string(),
            ecosystems: vec!["rust".to_string()],
            generated_at: "2026-10-26T10:00:00Z".to_string(),
            state: load_state(conn).unwrap(),
            checkpoint,
            git: GitState::NotARepo,
            project_context: CaptureResult::default(),
        }
    }

    fn prompt(conn: &Connection) -> String {
        build_prompt(&input(conn, CheckpointNote::NoneSaved))
    }

    /// The text of one `## heading` section.
    fn section<'a>(text: &'a str, title: &str) -> &'a str {
        let marker = format!("## {}", title);
        let start = text
            .find(&marker)
            .unwrap_or_else(|| panic!("no section {:?} in:\n{}", title, text));
        let rest = &text[start..];
        match rest[3..].find("\n## ") {
            Some(end) => &rest[..end + 3],
            None => rest,
        }
    }

    fn has_section(text: &str, title: &str) -> bool {
        text.contains(&format!("## {}", title))
    }

    fn count(haystack: &str, needle: &str) -> usize {
        haystack.matches(needle).count()
    }

    fn user(conn: &mut Connection, kind: EntryKind, text: &str) -> i64 {
        add_entry(conn, kind, text, Source::User).unwrap().id
    }

    fn ai(conn: &mut Connection, kind: EntryKind, text: &str) -> i64 {
        add_entry(conn, kind, text, Source::AiSuggested).unwrap().id
    }

    /// A realistic mixed state: user and AI items, claims, done work, abandoned work.
    fn realistic() -> Connection {
        let mut c = memory_db();
        let t1 = create_task(&mut c, "Build login", "OAuth flow with sessions", Source::User).unwrap();
        set_task_status(&mut c, t1.id, Status::InProgress).unwrap();
        let s1 = add_subtask(&mut c, "Schema migration", Source::User).unwrap();
        set_subtask_status(&mut c, s1.id, Status::Done).unwrap();
        let s2 = add_subtask(&mut c, "Route handlers", Source::AiSuggested).unwrap();
        set_subtask_status(&mut c, s2.id, Status::ClaimedDone).unwrap();
        let s3 = add_subtask(&mut c, "Session handling", Source::User).unwrap();
        set_subtask_status(&mut c, s3.id, Status::InProgress).unwrap();
        add_subtask(&mut c, "Integration suite", Source::User).unwrap();
        add_subtask(&mut c, "Rate limiting", Source::AiSuggested).unwrap();
        let old = add_subtask(&mut c, "Old idea", Source::User).unwrap();
        set_subtask_status(&mut c, old.id, Status::Abandoned).unwrap();

        user(&mut c, EntryKind::Decision, "Use SQLite");
        ai(&mut c, EntryKind::Decision, "Use Postgres");
        user(&mut c, EntryKind::Issue, "Flaky CI");
        ai(&mut c, EntryKind::Issue, "Memory leak suspected");
        user(&mut c, EntryKind::FailedApproach, "Global mutex");
        user(&mut c, EntryKind::NextAction, "Write the session tests");
        ai(&mut c, EntryKind::NextAction, "Refactor everything");

        create_task(&mut c, "Write docs", "", Source::User).unwrap();
        let ci = create_task(&mut c, "Set up CI", "", Source::User).unwrap();
        set_task_status(&mut c, ci.id, Status::Done).unwrap();
        create_task(&mut c, "Evaluate caching", "", Source::AiSuggested).unwrap();
        let deploy = create_task(&mut c, "Deploy pipeline", "", Source::AiSuggested).unwrap();
        set_task_status(&mut c, deploy.id, Status::ClaimedDone).unwrap();
        c
    }

    // --- realistic state ----------------------------------------------------

    #[test]
    fn a_realistic_state_produces_the_expected_prompt() {
        let c = realistic();
        let text = prompt(&c);

        assert!(text.starts_with("# Resume prompt: demo-app\n"));
        assert!(text.contains("Detected project type: rust"));
        assert!(text.contains("Generated 2026-10-26T10:00:00Z by FREELOADER"));
        assert!(text.contains("No AI wrote this summary."));

        let objective = section(&text, H_OBJECTIVE);
        assert!(objective.contains("#1 Build login - status: in progress"));
        assert!(objective.contains("Description: OAuth flow with sessions"));

        let progress = section(&text, H_PROGRESS);
        assert!(progress.contains("Marked done by me:\n- #1 Schema migration"));
        assert!(progress.contains("Claimed done by an AI - NOT verified:\n- #2 Route handlers"));
        assert!(progress.contains("In progress:\n- #3 Session handling"));
        assert!(progress.contains("Remaining:\n- #4 Integration suite"));
        assert!(progress.contains("(1 abandoned subtask(s) omitted)"));
        assert!(!progress.contains("Rate limiting"), "unconfirmed items are not progress");
        assert!(!progress.contains("Old idea"));

        let other = section(&text, H_OTHER);
        assert!(other.contains("Completed (marked done by me):\n- #3 Set up CI"));
        assert!(other.contains("Claimed done by an AI - NOT verified:\n- #5 Deploy pipeline"));
        assert!(other.contains("- #2 Write docs (todo)"));
        assert!(!other.contains("Evaluate caching"));

        let decisions = section(&text, H_DECISIONS);
        assert!(decisions.contains("#1 Use SQLite"));
        assert!(!decisions.contains("Use Postgres"));
        assert!(section(&text, H_ISSUES).contains("#3 Flaky CI"));
        assert!(!section(&text, H_ISSUES).contains("Memory leak"));
        assert!(section(&text, H_FAILED).contains("#5 Global mutex"));

        let next = section(&text, H_NEXT);
        assert!(next.contains("Write the session tests"));
        assert!(next.contains("Suggested by an AI (NOT confirmed by me): Refactor everything"));

        let unaccepted = section(&text, H_UNACCEPTED);
        assert!(unaccepted.contains("Ignore these unless I confirm them:"));
        assert!(unaccepted.contains("task #4: Evaluate caching"));
        assert!(unaccepted.contains("subtask #5: Rate limiting"));
        assert!(unaccepted.contains("decision #2: Use Postgres"));
        assert!(unaccepted.contains("issue #4: Memory leak suspected"));
        assert!(!unaccepted.contains("Refactor everything"), "shown once, under Next action");

        assert!(!has_section(&text, H_NOT_RECORDED));
    }

    #[test]
    fn sections_appear_in_a_stable_logical_order() {
        let c = realistic();
        let text = prompt(&c);
        let order = [
            H_OBJECTIVE,
            H_PROGRESS,
            H_OTHER,
            H_DECISIONS,
            H_ISSUES,
            H_FAILED,
            H_NEXT,
            H_UNACCEPTED,
            H_VERIFY,
            H_CHECKPOINT,
            H_GIT,
            H_CONTINUE,
        ];
        let mut last = 0;
        for title in order {
            let at = text.find(&format!("## {}", title)).unwrap();
            assert!(at >= last, "{} is out of order", title);
            last = at;
        }
    }

    #[test]
    fn building_the_prompt_is_deterministic_and_read_only() {
        let c = realistic();
        let before = load_state(&c).unwrap();
        let a = prompt(&c);
        let b = prompt(&c);
        assert_eq!(a, b);
        assert_eq!(load_state(&c).unwrap(), before);
        assert!(a.ends_with('\n'));
    }

    // --- provenance and verification ----------------------------------------

    #[test]
    fn unconfirmed_ai_decisions_are_never_presented_as_accepted() {
        let mut c = memory_db();
        ai(&mut c, EntryKind::Decision, "Rewrite in Go");
        let text = prompt(&c);
        assert!(!has_section(&text, H_DECISIONS));
        assert!(section(&text, H_UNACCEPTED).contains("decision #1: Rewrite in Go"));
        assert!(section(&text, H_NOT_RECORDED).contains("accepted decisions"));
    }

    #[test]
    fn confirming_an_ai_decision_accepts_it_and_labels_its_origin() {
        let mut c = memory_db();
        let id = ai(&mut c, EntryKind::Decision, "Use Postgres");
        confirm(&mut c, ItemKind::Decision, id).unwrap();
        let text = prompt(&c);
        let decisions = section(&text, H_DECISIONS);
        assert!(decisions.contains("#1 Use Postgres [suggested by an AI; I confirmed it]"));
        assert!(!has_section(&text, H_UNACCEPTED));
    }

    #[test]
    fn ai_claims_are_reported_as_not_verified_never_as_done() {
        let mut c = memory_db();
        create_task(&mut c, "Feature", "", Source::User).unwrap();
        let s = add_subtask(&mut c, "AI step", Source::AiSuggested).unwrap();
        set_subtask_status(&mut c, s.id, Status::ClaimedDone).unwrap();

        let text = prompt(&c);
        let progress = section(&text, H_PROGRESS);
        assert!(progress.contains("Claimed done by an AI - NOT verified:"));
        assert!(progress.contains("#1 AI step (this item is also an unconfirmed AI suggestion)"));
        assert!(!progress.contains("Marked done by me"));
        assert!(section(&text, H_VERIFY).contains("0 task(s), 0 subtask(s)"));
        assert!(section(&text, H_VERIFY).contains("1 completion claim(s) made by an AI"));
        assert_eq!(count(&text, "AI step"), 1, "an item must not be repeated");
    }

    #[test]
    fn work_counts_as_done_only_after_the_user_confirms_and_completes_it() {
        let mut c = memory_db();
        create_task(&mut c, "Feature", "", Source::User).unwrap();
        let s = add_subtask(&mut c, "AI step", Source::AiSuggested).unwrap();
        set_subtask_status(&mut c, s.id, Status::ClaimedDone).unwrap();
        confirm(&mut c, ItemKind::Subtask, s.id).unwrap();
        // Confirmed but still only a claim.
        let text = prompt(&c);
        assert!(section(&text, H_PROGRESS).contains("Claimed done by an AI - NOT verified:\n- #1 AI step\n"));

        set_subtask_status(&mut c, s.id, Status::Done).unwrap();
        let text = prompt(&c);
        let progress = section(&text, H_PROGRESS);
        assert!(progress.contains("Marked done by me:\n- #1 AI step"));
        assert!(!progress.contains("NOT verified"));
        assert!(section(&text, H_VERIFY).contains("0 task(s), 1 subtask(s)"));
        assert!(section(&text, H_VERIFY).contains("No unverified completion claims are recorded."));
    }

    #[test]
    fn a_task_claimed_done_is_flagged_in_the_objective() {
        let mut c = memory_db();
        let t = create_task(&mut c, "Ship it", "", Source::AiSuggested).unwrap();
        set_task_status(&mut c, t.id, Status::ClaimedDone).unwrap();
        let text = prompt(&c);
        let objective = section(&text, H_OBJECTIVE);
        assert!(objective.contains("CLAIMED DONE BY AN AI - NOT VERIFIED"));
        assert!(objective.contains("[AI suggestion, NOT confirmed by me]"));
    }

    #[test]
    fn a_task_the_user_marked_done_says_so() {
        let mut c = memory_db();
        let t = create_task(&mut c, "Ship it", "", Source::User).unwrap();
        set_task_status(&mut c, t.id, Status::Done).unwrap();
        let text = prompt(&c);
        assert!(section(&text, H_OBJECTIVE).contains("status: done (marked done by me)"));
        assert!(section(&text, H_VERIFY).contains("1 task(s), 0 subtask(s)"));
    }

    #[test]
    fn tests_are_always_reported_as_unknown() {
        let c = realistic();
        let text = prompt(&c);
        assert!(section(&text, H_VERIFY).contains("test status is UNKNOWN"));
        assert!(section(&text, H_VERIFY).contains("Do not assume the tests pass."));
    }

    // --- next action ---------------------------------------------------------

    #[test]
    fn next_action_variants() {
        // None at all.
        let mut c = memory_db();
        create_task(&mut c, "T", "", Source::User).unwrap();
        assert!(section(&prompt(&c), H_NEXT).contains("None recorded."));

        // Only an AI suggestion: flagged, and no confirmed one is claimed.
        ai(&mut c, EntryKind::NextAction, "Do X");
        let next = prompt(&c);
        let next = section(&next, H_NEXT);
        assert!(next.contains("No confirmed next action is recorded."));
        assert!(next.contains("Suggested by an AI (NOT confirmed by me): Do X"));

        // A confirmed one, then a newer AI suggestion: both shown, the confirmed one first.
        user(&mut c, EntryKind::NextAction, "Do Y");
        ai(&mut c, EntryKind::NextAction, "Do Z");
        let text = prompt(&c);
        let next = section(&text, H_NEXT);
        assert!(next.find("Do Y").unwrap() < next.find("Suggested by an AI").unwrap());
        assert!(next.contains("Suggested by an AI (NOT confirmed by me): Do Z"));
        assert!(!next.contains("Do X"), "superseded suggestions are not shown");

        // A newer user action supersedes older AI suggestions entirely.
        user(&mut c, EntryKind::NextAction, "Do W");
        let text = prompt(&c);
        let next = section(&text, H_NEXT);
        assert!(next.contains("Do W"));
        assert!(!next.contains("Suggested by an AI"));
    }

    #[test]
    fn next_action_without_a_current_task_is_stated_plainly() {
        let c = memory_db();
        assert!(section(&prompt(&c), H_NEXT).contains("None recorded (there is no current task)."));
    }

    // --- empty and incomplete state ------------------------------------------

    #[test]
    fn an_empty_project_gives_an_honest_minimal_prompt() {
        let c = memory_db();
        let i = input(&c, CheckpointNote::NoneSaved);
        assert!(i.is_blank());
        let text = build_prompt(&i);

        assert!(section(&text, H_OBJECTIVE)
            .contains("No current objective is recorded (no tasks exist yet)."));
        assert!(!has_section(&text, H_PROGRESS));
        assert!(!has_section(&text, H_OTHER));
        assert!(!has_section(&text, H_DECISIONS));
        let missing = section(&text, H_NOT_RECORDED);
        for what in ["accepted decisions", "known issues", "failed approaches"] {
            assert!(missing.contains(what), "{}", what);
        }
        assert!(section(&text, H_NEXT).contains("None recorded"));
        assert!(section(&text, H_CHECKPOINT).contains("None saved"));
        assert!(section(&text, H_VERIFY).contains("UNKNOWN"));
        assert!(has_section(&text, H_CONTINUE));
    }

    #[test]
    fn tasks_without_a_current_one_are_not_invented_into_an_objective() {
        let mut c = memory_db();
        create_task(&mut c, "Open task", "", Source::User).unwrap();
        c.execute("UPDATE tasks SET is_current = 0", []).unwrap();
        let text = prompt(&c);
        assert!(section(&text, H_OBJECTIVE).contains("none is selected as current"));
        assert!(!has_section(&text, H_PROGRESS));
        assert!(section(&text, H_OTHER).contains("#1 Open task (todo)"));
    }

    #[test]
    fn a_current_task_without_subtasks_says_so() {
        let mut c = memory_db();
        create_task(&mut c, "Lonely", "", Source::User).unwrap();
        let text = prompt(&c);
        assert!(section(&text, H_PROGRESS).contains("No subtasks are recorded for this task."));
        assert!(!prompt(&c).contains("Remaining"));
    }

    #[test]
    fn a_task_with_only_unconfirmed_subtasks_reports_no_confirmed_work() {
        let mut c = memory_db();
        create_task(&mut c, "T", "", Source::User).unwrap();
        add_subtask(&mut c, "Maybe this", Source::AiSuggested).unwrap();
        let text = prompt(&c);
        assert!(section(&text, H_PROGRESS).contains("No confirmed, active subtasks"));
        assert!(section(&text, H_UNACCEPTED).contains("subtask #1: Maybe this"));
        assert_eq!(count(&text, "Maybe this"), 1);
    }

    #[test]
    fn entries_of_other_tasks_are_left_out_and_orphans_are_kept() {
        use crate::state::{Entry, Snapshot, Task};
        fn task(id: i64, current: bool) -> Task {
            Task {
                id,
                title: format!("task {}", id),
                description: String::new(),
                status: Status::Todo,
                source: Source::User,
                confirmed: true,
                is_current: current,
                created_at: "t".to_string(),
                updated_at: "t".to_string(),
            }
        }
        fn issue(id: i64, task_id: Option<i64>, text: &str) -> Entry {
            Entry {
                id,
                kind: EntryKind::Issue,
                task_id,
                text: text.to_string(),
                source: Source::User,
                confirmed: true,
                resolved: false,
                created_at: "t".to_string(),
                updated_at: "t".to_string(),
            }
        }
        let state = Snapshot {
            format: 1,
            tasks: vec![task(1, true), task(2, false)],
            subtasks: Vec::new(),
            entries: vec![
                issue(1, Some(1), "mine"),
                issue(2, Some(2), "belongs to the other task"),
                issue(3, Some(99), "task 99 no longer exists"),
                issue(4, None, "project-wide"),
            ],
        };
        let text = build_prompt(&ResumeInput {
            project_name: "p".to_string(),
            ecosystems: Vec::new(),
            generated_at: "now".to_string(),
            state,
            checkpoint: CheckpointNote::NoneSaved,
            git: GitState::NotARepo,
            project_context: CaptureResult::default(),
        });
        let issues = section(&text, H_ISSUES);
        assert!(issues.contains("mine"));
        assert!(issues.contains("project-wide"));
        assert!(issues.contains("task 99 no longer exists"), "orphans must not crash or vanish");
        assert!(!issues.contains("belongs to the other task"));
    }

    #[test]
    fn resolved_issues_are_not_listed() {
        let mut c = memory_db();
        let id = user(&mut c, EntryKind::Issue, "fixed already");
        crate::state::resolve_issue(&mut c, id).unwrap();
        let text = prompt(&c);
        assert!(!text.contains("fixed already"));
        assert!(section(&text, H_NOT_RECORDED).contains("known issues"));
    }

    // --- checkpoint notes ----------------------------------------------------

    fn info(id: i64, message: &str, restored_from: Option<i64>) -> CheckpointInfo {
        CheckpointInfo {
            id,
            created_at: "2026-10-25T09:00:00Z".to_string(),
            message: message.to_string(),
            restored_from,
        }
    }

    #[test]
    fn checkpoint_section_covers_every_case() {
        let c = memory_db();
        let unchanged = build_prompt(&input(
            &c,
            CheckpointNote::Latest {
                info: info(3, "end of day", None),
                unchanged_since: true,
            },
        ));
        let sec = section(&unchanged, H_CHECKPOINT);
        assert!(sec.contains("#3 saved 2026-10-25T09:00:00Z - \"end of day\"."));
        assert!(sec.contains("have not changed since this checkpoint"));

        let changed = build_prompt(&input(
            &c,
            CheckpointNote::Latest {
                info: info(4, "", Some(2)),
                unchanged_since: false,
            },
        ));
        let sec = section(&changed, H_CHECKPOINT);
        assert!(sec.contains("#4 saved 2026-10-25T09:00:00Z (a restore of #2)."));
        assert!(sec.contains("HAVE changed since this checkpoint"));

        let broken = build_prompt(&input(
            &c,
            CheckpointNote::Unreadable {
                id: 5,
                saved_at: "2026-10-25T09:00:00Z".to_string(),
                reason: "damaged".to_string(),
            },
        ));
        let sec = section(&broken, H_CHECKPOINT);
        assert!(sec.contains("#5 saved 2026-10-25T09:00:00Z could not be read (damaged)"));
        assert!(sec.contains("UNKNOWN"));
    }

    // --- Git state -------------------------------------------------------------

    use crate::git::GitInfo;

    fn prompt_with_git(conn: &Connection, git: GitState) -> String {
        let mut i = input(conn, CheckpointNote::NoneSaved);
        i.git = git;
        build_prompt(&i)
    }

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
    fn not_a_repo_renders_a_minimal_honest_line() {
        let c = memory_db();
        let text = prompt_with_git(&c, GitState::NotARepo);
        assert!(section(&text, H_GIT).contains("not inside a Git repository"));
    }

    #[test]
    fn git_unavailable_is_reported_without_breaking_the_rest_of_the_prompt() {
        let c = memory_db();
        let text = prompt_with_git(
            &c,
            GitState::Unavailable("git is not installed or not on PATH".to_string()),
        );
        let sec = section(&text, H_GIT);
        assert!(sec.contains("Git could not be inspected"));
        assert!(sec.contains("not installed"));
        assert!(has_section(&text, H_CONTINUE), "the rest of the prompt is still produced");
    }

    #[test]
    fn a_repo_error_is_distinguished_from_not_a_repo() {
        let c = memory_db();
        let text = prompt_with_git(&c, GitState::RepoError("permission denied".to_string()));
        let sec = section(&text, H_GIT);
        assert!(sec.contains("could not be read"));
        assert!(sec.contains("permission denied"));
        assert!(sec.contains("UNKNOWN"));
        assert!(
            !sec.contains("not inside a Git repository"),
            "a real access error must not be misreported as no repository"
        );
    }

    #[test]
    fn unexpected_git_output_is_reported_as_unknown() {
        let c = memory_db();
        let text = prompt_with_git(&c, GitState::Unexpected("weird output".to_string()));
        let sec = section(&text, H_GIT);
        assert!(sec.contains("did not recognize"));
        assert!(sec.contains("UNKNOWN"));
    }

    #[test]
    fn a_clean_present_repo_says_so() {
        let c = memory_db();
        let text = prompt_with_git(&c, GitState::Present(blank_git_info()));
        let sec = section(&text, H_GIT);
        assert!(sec.contains("Branch: main"));
        assert!(sec.contains("Working tree is clean."));
    }

    #[test]
    fn detached_head_is_shown_without_a_fabricated_hash() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.branch = BranchState::Detached;
        let text = prompt_with_git(&c, GitState::Present(info));
        assert!(section(&text, H_GIT).contains("Branch: detached HEAD"));
    }

    #[test]
    fn a_dirty_repo_lists_staged_unstaged_untracked_and_conflicted_separately() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.branch = BranchState::Named("feature/x".to_string());
        info.ahead = Some(2);
        info.behind = Some(1);
        info.staged = vec![ChangeEntry {
            path: "new-name.rs".to_string(),
            orig_path: Some("old-name.rs".to_string()),
        }];
        info.unstaged = vec![ChangeEntry {
            path: "src/main.rs".to_string(),
            orig_path: None,
        }];
        info.untracked = vec!["scratch.txt".to_string()];
        info.conflicted = vec!["merge.rs".to_string()];
        info.staged_stat = Some(DiffStat {
            file_lines: vec![" new-name.rs | 2 ++".to_string()],
            summary: Some(" 1 file changed, 2 insertions(+)".to_string()),
        });

        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(sec.contains("Branch: feature/x"));
        assert!(sec.contains("Ahead 2 / behind 1 commit(s) versus upstream."));
        assert!(sec.contains("Staged changes:"));
        assert!(sec.contains("new-name.rs (renamed from old-name.rs)"));
        assert!(sec.contains("Unstaged changes:"));
        assert!(sec.contains("src/main.rs"));
        assert!(sec.contains("Untracked files:"));
        assert!(sec.contains("scratch.txt"));
        assert!(sec.contains("Conflicted files"));
        assert!(sec.contains("merge.rs"));
        assert!(sec.contains("Staged change summary:"));
        assert!(sec.contains("1 file changed, 2 insertions(+)"));
        assert!(!sec.contains("Working tree is clean."));
    }

    #[test]
    fn large_change_sets_stay_bounded_like_every_other_list() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.staged = (0..40)
            .map(|i| ChangeEntry {
                path: format!("file-{}.rs", i),
                orig_path: None,
            })
            .collect();

        let text = prompt_with_git(&c, GitState::Present(info));
        assert!(text.len() < 10_000, "{} bytes", text.len());
        assert!(text.contains("more not shown)"));
    }

    #[test]
    fn query_failure_warnings_are_surfaced_not_silently_dropped() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.branch = BranchState::Unknown("git status failed".to_string());
        info.warnings = vec!["`git status` failed: fatal: something went wrong".to_string()];

        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(sec.contains("Branch: UNKNOWN"));
        assert!(sec.contains("Git warnings"));
        assert!(sec.contains("git status` failed"));
    }

    // --- sensitive-path withholding ---------------------------------------------

    #[test]
    fn env_files_and_variants_are_sensitive() {
        assert!(is_sensitive_path(".env"));
        assert!(is_sensitive_path(".env.local"));
        assert!(is_sensitive_path(".env.production"));
        assert!(is_sensitive_path("nested/dir/.env"));
        assert!(!is_sensitive_path("environment.rs"));
        assert!(!is_sensitive_path("env.rs"));
    }

    #[test]
    fn private_key_and_credential_filenames_are_sensitive() {
        assert!(is_sensitive_path("id_rsa"));
        assert!(is_sensitive_path("server.pem"));
        assert!(is_sensitive_path("server.key"));
        assert!(is_sensitive_path("creds.p12"));
        assert!(is_sensitive_path("credentials.json"));
        assert!(is_sensitive_path(".npmrc"));
        assert!(is_sensitive_path(".git-credentials"));
        assert!(!is_sensitive_path("keyboard.rs"));
        assert!(!is_sensitive_path("src/main.rs"));
    }

    #[test]
    fn paths_inside_sensitive_directories_are_sensitive_regardless_of_filename() {
        assert!(is_sensitive_path(".ssh/config"));
        assert!(is_sensitive_path(".aws/config"));
        assert!(is_sensitive_path("secrets/anything.txt"));
        assert!(is_sensitive_path("deep/nested/.gnupg/pubring.kbx"));
        assert!(!is_sensitive_path("src/secrets_module.rs"), "a filename that merely contains \"secrets\" is not a sensitive directory");
    }

    #[test]
    fn pypirc_is_sensitive() {
        assert!(is_sensitive_path(".pypirc"));
    }

    #[test]
    fn credentials_and_secrets_wildcards_match_any_extension_but_not_mere_substrings() {
        assert!(is_sensitive_path("credentials.yaml"));
        assert!(is_sensitive_path("credentials.ini"));
        assert!(is_sensitive_path("secrets.toml"));
        assert!(is_sensitive_path("secrets"));
        assert!(!is_sensitive_path("secrets_module.rs"));
        assert!(!is_sensitive_path("credentialsmanager.py"));
    }

    #[test]
    fn freeloader_state_directory_is_sensitive() {
        assert!(is_sensitive_path(".freeloader/state.db"));
        assert!(is_sensitive_path("nested/.freeloader/config.toml"));
    }

    #[test]
    fn matching_is_case_insensitive() {
        assert!(is_sensitive_path(".ENV"));
        assert!(is_sensitive_path("ID_RSA"));
        assert!(is_sensitive_path(".Env.Local"));
        assert!(is_sensitive_path(".SSH/config"));
        assert!(is_sensitive_path("Secrets/Token.txt"));
    }

    #[test]
    fn windows_path_separators_are_normalized_before_matching() {
        assert!(is_sensitive_path(r"secrets\token.txt"));
        assert!(is_sensitive_path(r".ssh\id_rsa"));
        assert!(is_sensitive_path(r"nested\dir\.env"));
    }

    #[test]
    fn ordinary_paths_are_not_flagged() {
        assert!(!is_sensitive_path("src/main.rs"));
        assert!(!is_sensitive_path("README.md"));
        assert!(!is_sensitive_path(".gitignore"));
        assert!(!is_sensitive_path("Cargo.toml"));
    }

    #[test]
    fn an_untracked_env_file_is_withheld_from_resume_output() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.untracked = vec![".env".to_string(), ".gitignore".to_string()];
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains(".env\n") && !sec.ends_with(".env"), "section:\n{sec}");
        assert!(!sec.contains("- .env"), "the literal filename must not appear:\n{sec}");
        assert!(sec.contains(".gitignore"), "the non-sensitive file must still be shown:\n{sec}");
        assert!(sec.contains("1 file(s) withheld"), "section:\n{sec}");
    }

    #[test]
    fn a_staged_credential_file_is_withheld() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.staged = vec![ChangeEntry {
            path: "config/credentials.json".to_string(),
            orig_path: None,
        }];
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains("credentials.json"), "section:\n{sec}");
        assert!(sec.contains("Staged changes:"));
        assert!(sec.contains("1 file(s) withheld"), "section:\n{sec}");
        // Nothing sensitive and nothing else staged, so the withheld-count line is
        // the *only* bullet under "Staged changes:" - there is no dangling empty
        // visible-items bullet above it.
        assert!(
            sec.contains("Staged changes:\n- (1 file(s) withheld"),
            "the withheld note should immediately follow the heading with no empty bullets before it:\n{sec}"
        );
    }

    #[test]
    fn an_unstaged_private_key_is_withheld() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.unstaged = vec![
            ChangeEntry { path: "id_rsa".to_string(), orig_path: None },
            ChangeEntry { path: "src/main.rs".to_string(), orig_path: None },
        ];
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains("id_rsa"), "section:\n{sec}");
        assert!(sec.contains("src/main.rs"));
        assert!(sec.contains("1 file(s) withheld"), "section:\n{sec}");
    }

    #[test]
    fn a_rename_is_withheld_if_either_side_is_sensitive() {
        let c = memory_db();
        let mut info = blank_git_info();
        // Sensitive source, ordinary destination: the new name must not leak the
        // fact that it used to be a secrets file by showing up un-redacted next
        // to the withheld-source name.
        info.staged = vec![ChangeEntry {
            path: "config.txt".to_string(),
            orig_path: Some(".env".to_string()),
        }];
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains(".env"), "section:\n{sec}");
        assert!(!sec.contains("config.txt"), "the destination side must also be withheld:\n{sec}");
        assert!(sec.contains("1 file(s) withheld"), "section:\n{sec}");
    }

    #[test]
    fn a_rename_into_a_sensitive_destination_is_also_withheld() {
        let c = memory_db();
        let mut info = blank_git_info();
        // Ordinary source, sensitive destination: the opposite direction must be
        // caught too.
        info.unstaged = vec![ChangeEntry {
            path: "id_ed25519".to_string(),
            orig_path: Some("key_backup.txt".to_string()),
        }];
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains("id_ed25519"), "section:\n{sec}");
        assert!(!sec.contains("key_backup.txt"), "section:\n{sec}");
        assert!(sec.contains("1 file(s) withheld"), "section:\n{sec}");
    }

    #[test]
    fn a_conflicted_sensitive_file_is_withheld() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.conflicted = vec![".env".to_string(), "src/main.rs".to_string()];
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains("- .env"), "section:\n{sec}");
        assert!(sec.contains("src/main.rs"));
        assert!(sec.contains("1 file(s) withheld"), "section:\n{sec}");
    }

    #[test]
    fn a_sensitive_diff_stat_line_is_withheld_but_the_summary_stays() {
        let c = memory_db();
        let mut info = blank_git_info();
        info.staged = vec![ChangeEntry { path: ".env".to_string(), orig_path: None }];
        info.staged_stat = Some(DiffStat {
            file_lines: vec![" .env | 3 +++".to_string()],
            summary: Some(" 1 file changed, 3 insertions(+)".to_string()),
        });
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains(".env |"), "section:\n{sec}");
        assert!(sec.contains("1 file changed, 3 insertions"), "the aggregate totals are not withheld:\n{sec}");
    }

    #[test]
    fn a_sensitive_rename_in_a_diff_stat_summary_is_withheld() {
        // `git diff --stat` renders a rename as "old => new | N ++--" (or the
        // common-prefix-compressed "{old => new}" form); either side being
        // sensitive must withhold the whole line.
        let c = memory_db();
        let mut info = blank_git_info();
        info.unstaged_stat = Some(DiffStat {
            file_lines: vec![
                " .env => config.txt | 1 +".to_string(),
                " src/{old.rs => new.rs} | 2 +-".to_string(),
            ],
            summary: Some(" 2 files changed, 3 insertions(+)".to_string()),
        });
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains(".env"), "section:\n{sec}");
        assert!(sec.contains("old.rs => new.rs"), "an ordinary rename line must still show:\n{sec}");
        assert!(sec.contains("1 file(s) withheld"), "section:\n{sec}");
    }

    #[test]
    fn withholding_does_not_change_the_working_tree_clean_determination() {
        // A staged-only .env file must not be reported as a clean working tree
        // just because its name is withheld from the listing.
        let c = memory_db();
        let mut info = blank_git_info();
        info.staged = vec![ChangeEntry { path: ".env".to_string(), orig_path: None }];
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(!sec.contains("Working tree is clean."), "section:\n{sec}");
    }

    #[test]
    fn withholding_does_not_change_the_overflow_cap_behavior() {
        // A large, entirely non-sensitive change set must still hit the ordinary
        // MAX_GIT_LIST_ITEMS overflow note, unaffected by the withholding pass.
        let c = memory_db();
        let mut info = blank_git_info();
        info.staged = (0..40)
            .map(|i| ChangeEntry { path: format!("file-{}.rs", i), orig_path: None })
            .collect();
        let text = prompt_with_git(&c, GitState::Present(info));
        let sec = section(&text, H_GIT);
        assert!(sec.contains("more not shown)"), "section:\n{sec}");
        assert!(!sec.contains("file(s) withheld"), "nothing here is sensitive:\n{sec}");
    }

    // --- conciseness and duplicates ------------------------------------------

    #[test]
    fn every_item_appears_exactly_once() {
        let c = realistic();
        let text = prompt(&c);
        for title in [
            "Build login",
            "Schema migration",
            "Route handlers",
            "Session handling",
            "Integration suite",
            "Rate limiting",
            "Use SQLite",
            "Use Postgres",
            "Flaky CI",
            "Memory leak suspected",
            "Global mutex",
            "Write the session tests",
            "Refactor everything",
            "Write docs",
            "Set up CI",
            "Evaluate caching",
            "Deploy pipeline",
        ] {
            assert_eq!(count(&text, title), 1, "{:?} in:\n{}", title, text);
        }
    }

    #[test]
    fn identical_entries_are_listed_once_and_confirmed_ones_win() {
        let mut c = memory_db();
        user(&mut c, EntryKind::Decision, "Use SQLite");
        user(&mut c, EntryKind::Decision, "  use   sqlite ");
        ai(&mut c, EntryKind::Decision, "USE SQLITE");
        // An AI copy of something the user already accepted must not reappear.
        let text = prompt(&c);
        assert_eq!(count(&text.to_lowercase(), "use sqlite"), 1, "{}", text);
        assert!(!has_section(&text, H_UNACCEPTED));

        // If the AI copy came first, the confirmed one still wins.
        let mut c = memory_db();
        ai(&mut c, EntryKind::Decision, "Use SQLite");
        user(&mut c, EntryKind::Decision, "Use SQLite");
        let text = prompt(&c);
        assert!(section(&text, H_DECISIONS).contains("#2 Use SQLite"));
        assert!(!has_section(&text, H_UNACCEPTED));
    }

    #[test]
    fn long_texts_are_clipped_with_a_visible_marker() {
        let mut c = memory_db();
        user(&mut c, EntryKind::Decision, &"word ".repeat(400));
        let text = prompt(&c);
        assert!(text.contains("[...truncated]"));
        assert!(!text.contains(&"word ".repeat(100)));
    }

    #[test]
    fn clipping_is_safe_for_multibyte_text() {
        let clipped = clip(&"é".repeat(500), 240);
        assert!(clipped.ends_with("[...truncated]"));
        assert_eq!(clipped.chars().filter(|c| *c == 'é').count(), 240);
        assert_eq!(clip("  short \n text ", 240), "short text");
    }

    #[test]
    fn big_projects_produce_bounded_prompts_with_overflow_notes() {
        use crate::state::{MAX_TEXT_CHARS, MAX_TITLE_CHARS};

        // Items exactly as long as the input limits allow, never longer. The distinguishing
        // prefix comes first so it survives clipping in the prompt.
        fn padded(prefix: &str, len: usize) -> String {
            let mut text = prefix.to_string();
            while text.chars().count() < len {
                text.push('x');
            }
            text
        }
        let title_of = |prefix: String| padded(&prefix, MAX_TITLE_CHARS);
        let text_of = |prefix: String| padded(&prefix, MAX_TEXT_CHARS);

        let mut c = memory_db();
        let first_title = title_of("current ".to_string());
        let first_description = text_of("desc ".to_string());
        create_task(&mut c, &first_title, &first_description, Source::User).unwrap();
        for i in 0..40 {
            add_subtask(&mut c, &title_of(format!("sub {} ", i)), Source::User).unwrap();
            add_subtask(&mut c, &title_of(format!("ai-sub {} ", i)), Source::AiSuggested).unwrap();
        }
        for i in 0..60 {
            user(&mut c, EntryKind::Decision, &text_of(format!("keep-decision {} ", i)));
            user(&mut c, EntryKind::Issue, &text_of(format!("keep-issue {} ", i)));
            user(&mut c, EntryKind::FailedApproach, &text_of(format!("keep-failed {} ", i)));
            ai(&mut c, EntryKind::Decision, &text_of(format!("ai-proposal {} ", i)));
            create_task(&mut c, &title_of(format!("task {} ", i)), "", Source::User).unwrap();
        }
        let text = prompt(&c);
        assert!(text.len() < 32_000, "prompt is {} bytes", text.len());
        assert!(text.contains("more not shown)"));
        assert!(text.contains("(45 older decision(s) not shown)"));
        // Only the newest accepted decisions are kept.
        assert!(text.contains("keep-decision 59 "));
        assert!(text.contains("keep-decision 45 "));
        assert!(!text.contains("keep-decision 44 "));
        assert!(!text.contains("keep-decision 0 "));
        // Long items are clipped, never dumped.
        assert!(!text.contains(&"x".repeat(1000)));
    }

    #[test]
    fn typical_projects_stay_small() {
        let c = realistic();
        assert!(prompt(&c).len() < 5_000, "{} bytes", prompt(&c).len());
    }

    // --- gathering from a real database --------------------------------------

    fn real_project() -> (tempfile::TempDir, Database) {
        let dir = tempdir().unwrap();
        crate::init::init_project(dir.path()).unwrap();
        let db = Database::open_existing(&ProjectPaths::new(dir.path()).db_file).unwrap();
        (dir, db)
    }

    #[test]
    fn gather_without_checkpoints_and_without_leaking_paths() {
        let (dir, mut db) = real_project();
        create_task(db.connection_mut(), "Real task", "", Source::User).unwrap();
        let input = gather(db.connection(), dir.path()).unwrap();
        assert_eq!(input.checkpoint, CheckpointNote::NoneSaved);
        assert!(!input.project_name.is_empty());
        assert!(!input.generated_at.is_empty());
        let text = build_prompt(&input);
        assert!(text.contains("Real task"));
        assert!(
            !text.contains(&dir.path().to_string_lossy().to_string()),
            "the prompt must not contain local paths"
        );
    }

    #[test]
    fn gather_compares_the_newest_checkpoint_with_the_working_state() {
        let (dir, mut db) = real_project();
        create_task(db.connection_mut(), "A", "", Source::User).unwrap();
        checkpoint::save(db.connection_mut(), "old").unwrap();
        checkpoint::save(db.connection_mut(), "new").unwrap();

        match gather(db.connection(), dir.path()).unwrap().checkpoint {
            CheckpointNote::Latest { info, unchanged_since } => {
                assert_eq!(info.message, "new", "only the newest checkpoint is used");
                assert!(unchanged_since);
            }
            other => panic!("unexpected: {:?}", other),
        }

        create_task(db.connection_mut(), "B", "", Source::User).unwrap();
        match gather(db.connection(), dir.path()).unwrap().checkpoint {
            CheckpointNote::Latest { unchanged_since, .. } => assert!(!unchanged_since),
            other => panic!("unexpected: {:?}", other),
        }
        let text = build_prompt(&gather(db.connection(), dir.path()).unwrap());
        assert!(text.contains("\"new\""));
        assert!(!text.contains("\"old\""), "older checkpoints are not listed");
    }

    #[test]
    fn after_a_restore_the_state_matches_the_restore_checkpoint() {
        let (dir, mut db) = real_project();
        create_task(db.connection_mut(), "A", "", Source::User).unwrap();
        let first = checkpoint::save(db.connection_mut(), "base").unwrap();
        create_task(db.connection_mut(), "B", "", Source::User).unwrap();
        checkpoint::restore(db.connection_mut(), first.id).unwrap();

        match gather(db.connection(), dir.path()).unwrap().checkpoint {
            CheckpointNote::Latest { info, unchanged_since } => {
                assert_eq!(info.restored_from, Some(first.id));
                assert!(unchanged_since);
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn a_damaged_newest_checkpoint_degrades_to_unknown_instead_of_failing() {
        let (dir, mut db) = real_project();
        create_task(db.connection_mut(), "A", "", Source::User).unwrap();
        db.connection()
            .execute(
                "INSERT INTO checkpoints (message, snapshot) VALUES ('broken', 'not json at all')",
                [],
            )
            .unwrap();
        let input = gather(db.connection(), dir.path()).unwrap();
        assert!(matches!(input.checkpoint, CheckpointNote::Unreadable { id: 1, .. }));
        let text = build_prompt(&input);
        assert!(section(&text, H_CHECKPOINT).contains("could not be read"));
        assert!(text.contains("A"), "the rest of the prompt is still produced");
    }

    #[test]
    fn a_missing_config_falls_back_to_detection() {
        let (dir, db) = real_project();
        std::fs::remove_file(ProjectPaths::new(dir.path()).config_file).unwrap();
        let input = gather(db.connection(), dir.path()).unwrap();
        assert!(!input.project_name.is_empty());
    }

    // --- export --------------------------------------------------------------

    #[test]
    fn export_writes_a_new_file_with_exactly_the_prompt() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("resume.txt");
        export_prompt(&path, "hello\nworld\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\nworld\n");
    }

    #[test]
    fn export_never_overwrites_an_existing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("resume.txt");
        std::fs::write(&path, "precious").unwrap();
        let err = export_prompt(&path, "new").unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        let message = err.to_string();
        assert!(message.contains("already exists"));
        assert!(message.contains("not overwritten"));
        assert!(message.contains("different file name"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "precious");
    }

    #[test]
    fn export_refuses_a_directory_and_a_missing_folder() {
        let dir = tempdir().unwrap();
        let err = export_prompt(dir.path(), "x").unwrap_err();
        assert!(err.to_string().contains("already exists"));

        let missing = dir.path().join("nope").join("resume.txt");
        let err = export_prompt(&missing, "x").unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        assert!(err.to_string().contains("folder does not exist"));
        assert!(!dir.path().join("nope").exists(), "no folders are created behind the user's back");
    }

    #[test]
    fn export_rejects_an_empty_path() {
        let err = export_prompt(Path::new(""), "x").unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        assert!(err.to_string().contains("--out"));
    }

    // --- Slice 4B.4: observed project context --------------------------------

    fn demo_files(dir: &Path) {
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(dir.join("README.md"), "# Demo\nREADME_CLAIM: everything works.\n").unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    }

    fn observed_context(dir: &Path) -> CaptureResult {
        capture::capture(dir, &discover::discover(dir))
    }

    fn prompt_with_context(conn: &Connection, ctx: CaptureResult) -> String {
        let mut i = input(conn, CheckpointNote::NoneSaved);
        i.project_context = ctx;
        build_prompt(&i)
    }

    #[test]
    fn an_empty_context_adds_no_section_and_keeps_every_existing_section() {
        let c = realistic();
        let text = prompt(&c);
        assert!(!has_section(&text, capture::H_OBSERVED));
        for heading in [H_OBJECTIVE, H_NEXT, H_VERIFY, H_CHECKPOINT, H_GIT, H_CONTINUE] {
            assert!(has_section(&text, heading), "missing {heading}");
        }
    }

    #[test]
    fn git_is_never_listed_as_a_project_type() {
        let c = realistic();
        let mut i = input(&c, CheckpointNote::NoneSaved);
        i.ecosystems = vec!["git".into(), "node".into(), "rust".into()];
        let text = build_prompt(&i);
        assert!(text.contains("Detected project type: node, rust\n"));
        assert!(!text.contains("git, node") && !text.contains("project type: git"));

        i.ecosystems = vec!["git".into()];
        assert!(!build_prompt(&i).contains("Detected project type"));
    }

    #[test]
    fn the_observed_section_is_inserted_after_git_and_changes_nothing_else() {
        let c = realistic();
        let dir = tempdir().unwrap();
        demo_files(dir.path());
        let ctx = observed_context(dir.path());
        let block = capture::render_lines(&ctx);
        assert!(!block.is_empty());

        let base = prompt(&c);
        let with = prompt_with_context(&c, ctx);
        let inserted = format!("{}\n\n", block[1..].join("\n"));
        assert_eq!(
            with.replacen(&inserted, "", 1),
            base,
            "everything except the inserted section must be byte-identical"
        );
        let at = |title: &str| with.find(&format!("## {}", title)).unwrap();
        assert!(at(H_GIT) < at(capture::H_OBSERVED) && at(capture::H_OBSERVED) < at(H_CONTINUE));
    }

    #[test]
    fn observed_file_text_never_becomes_a_decision_or_a_verified_claim() {
        let c = realistic();
        let dir = tempdir().unwrap();
        demo_files(dir.path());
        let base = prompt(&c);
        let with = prompt_with_context(&c, observed_context(dir.path()));

        let observed = section(&with, capture::H_OBSERVED);
        assert!(observed.contains("README_CLAIM: everything works."));
        assert!(observed.contains("UNVERIFIED") && observed.contains("not decisions I made"));
        assert!(observed.contains("does not mean the code works"));
        assert_eq!(count(&with, "README_CLAIM"), 1, "the claim appears only inside the observed section");
        for title in [H_DECISIONS, H_VERIFY, H_NEXT, H_PROGRESS] {
            assert_eq!(section(&with, title), section(&base, title), "{title} must not change");
        }
        assert!(with.contains("test status is UNKNOWN"));
    }

    #[test]
    fn a_hostile_project_cannot_inflate_the_observed_section() {
        let dir = tempdir().unwrap();
        // Ten supported files made of one-character lines (the worst case for the
        // per-line prefix), plus many nested projects with very long folder names.
        let tiny_lines = "a\n".repeat(100_000);
        for name in [
            "Cargo.toml", "package.json", "pyproject.toml", "requirements.txt", "go.mod",
            "pom.xml", "Gemfile", "composer.json", "README.md", "CMakeLists.txt",
        ] {
            fs::write(dir.path().join(name), &tiny_lines).unwrap();
        }
        for i in 0..40 {
            let long = format!("{}{}", "p".repeat(200), i);
            fs::create_dir_all(dir.path().join(&long)).unwrap();
            fs::write(dir.path().join(&long).join("package.json"), "{}\n").unwrap();
        }
        let ctx = observed_context(dir.path());
        assert!(ctx.files.len() <= capture::MAX_CAPTURED_FILES);
        let block = capture::render_lines(&ctx).join("\n");
        assert!(block.len() < 14_000, "observed section is {} bytes", block.len());
        assert!(!block.contains(&"p".repeat(130)), "long paths are shortened");
    }

    #[test]
    fn existing_prompt_size_limits_still_hold_with_a_realistic_project() {
        let c = realistic();
        let dir = tempdir().unwrap();
        demo_files(dir.path());
        let text = prompt_with_context(&c, observed_context(dir.path()));
        assert!(text.len() < 5_000, "{} bytes", text.len());
    }

    #[test]
    fn gather_reads_project_files_and_never_names_its_own_state_folder() {
        let (dir, db) = real_project();
        let fresh = gather(db.connection(), dir.path()).unwrap();
        assert!(
            capture::render_lines(&fresh.project_context).is_empty(),
            "a freshly initialised project has nothing worth an observed section"
        );
        assert!(!build_prompt(&fresh).contains(".freeloader"));

        demo_files(dir.path());
        let input = gather(db.connection(), dir.path()).unwrap();
        assert!(input.project_context.files.iter().any(|f| f.path == "Cargo.toml"));
        let text = build_prompt(&input);
        assert!(text.contains("## Observed project files"));
        assert!(!text.contains(&dir.path().to_string_lossy().to_string()));
    }

    #[test]
    fn gather_survives_unreadable_and_odd_project_files() {
        let (dir, db) = real_project();
        fs::create_dir_all(dir.path().join("README.md")).unwrap(); // a folder with a file's name
        fs::write(dir.path().join("package.json"), [0u8, 1, 2, 3]).unwrap(); // binary
        fs::write(dir.path().join("Cargo.toml"), [0xFFu8; 64]).unwrap(); // not text
        let input = gather(db.connection(), dir.path()).unwrap();
        let text = build_prompt(&input);
        assert!(text.contains("## Current objective"));
        assert!(input.project_context.files.is_empty());
    }
}
