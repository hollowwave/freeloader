//! Project state: tasks, subtasks, and recorded decisions / issues / failed approaches /
//! next actions, each with provenance (who said it, and has the user confirmed it).
//!
//! Core rules (also enforced by database constraints, see migration 2):
//! * Items created by the user are confirmed. Items marked as AI suggestions start
//!   unconfirmed and stay that way until the user runs `confirm`.
//! * Nothing becomes `done` unless the user explicitly sets it, and only if the item is
//!   confirmed. "An AI says it is finished" is its own status, `claimed_done`, which
//!   is reported as UNVERIFIED everywhere.
//! * Nothing is deleted. Next actions are appended; the newest one is current.
//!
//! Every function that changes data runs in a single transaction.

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use serde::{Deserialize, Serialize};

use crate::error::{DbContext, Error, Result};

pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_TEXT_CHARS: usize = 2000;
/// Version of the JSON layout stored in checkpoints.
pub const SNAPSHOT_FORMAT: u32 = 1;

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%SZ', 'now')";

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Todo,
    InProgress,
    Blocked,
    /// An AI said the work is finished. Not verified, not completion.
    ClaimedDone,
    /// The user verified the work is finished.
    Done,
    Abandoned,
}

impl Status {
    pub const ALL: [Status; 6] = [
        Status::Todo,
        Status::InProgress,
        Status::Blocked,
        Status::ClaimedDone,
        Status::Done,
        Status::Abandoned,
    ];

    /// The value stored in the database and in checkpoints.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Todo => "todo",
            Status::InProgress => "in_progress",
            Status::Blocked => "blocked",
            Status::ClaimedDone => "claimed_done",
            Status::Done => "done",
            Status::Abandoned => "abandoned",
        }
    }

    pub fn from_db(value: &str) -> Option<Status> {
        Status::ALL.iter().copied().find(|s| s.as_str() == value)
    }

    /// Human-readable label.
    pub fn label(self) -> &'static str {
        match self {
            Status::Todo => "todo",
            Status::InProgress => "in progress",
            Status::Blocked => "blocked",
            Status::ClaimedDone => "claimed done, NOT verified",
            Status::Done => "done",
            Status::Abandoned => "abandoned",
        }
    }

    /// Not finished and not dropped.
    pub fn is_open(self) -> bool {
        !matches!(self, Status::Done | Status::Abandoned)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    User,
    AiSuggested,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::User => "user",
            Source::AiSuggested => "ai_suggested",
        }
    }

    pub fn from_db(value: &str) -> Option<Source> {
        match value {
            "user" => Some(Source::User),
            "ai_suggested" => Some(Source::AiSuggested),
            _ => None,
        }
    }

    pub fn from_ai_flag(ai: bool) -> Source {
        if ai {
            Source::AiSuggested
        } else {
            Source::User
        }
    }

    /// User-created items are confirmed from the start; AI suggestions are not.
    pub fn initially_confirmed(self) -> bool {
        self == Source::User
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Decision,
    Issue,
    FailedApproach,
    NextAction,
}

impl EntryKind {
    pub const ALL: [EntryKind; 4] = [
        EntryKind::Decision,
        EntryKind::Issue,
        EntryKind::FailedApproach,
        EntryKind::NextAction,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            EntryKind::Decision => "decision",
            EntryKind::Issue => "issue",
            EntryKind::FailedApproach => "failed_approach",
            EntryKind::NextAction => "next_action",
        }
    }

    pub fn from_db(value: &str) -> Option<EntryKind> {
        EntryKind::ALL.iter().copied().find(|k| k.as_str() == value)
    }

    pub fn label(self) -> &'static str {
        match self {
            EntryKind::Decision => "decision",
            EntryKind::Issue => "issue",
            EntryKind::FailedApproach => "failed approach",
            EntryKind::NextAction => "next action",
        }
    }
}

/// What `confirm` can be pointed at. The names match the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Task,
    Subtask,
    Decision,
    Issue,
    FailedApproach,
    NextAction,
}

impl ItemKind {
    /// The word used on the command line.
    pub fn command_name(self) -> &'static str {
        match self {
            ItemKind::Task => "task",
            ItemKind::Subtask => "subtask",
            ItemKind::Decision => "decision",
            ItemKind::Issue => "issue",
            ItemKind::FailedApproach => "failed",
            ItemKind::NextAction => "next",
        }
    }

    pub fn entry_kind(self) -> Option<EntryKind> {
        match self {
            ItemKind::Task | ItemKind::Subtask => None,
            ItemKind::Decision => Some(EntryKind::Decision),
            ItemKind::Issue => Some(EntryKind::Issue),
            ItemKind::FailedApproach => Some(EntryKind::FailedApproach),
            ItemKind::NextAction => Some(EntryKind::NextAction),
        }
    }
}

impl From<EntryKind> for ItemKind {
    fn from(kind: EntryKind) -> ItemKind {
        match kind {
            EntryKind::Decision => ItemKind::Decision,
            EntryKind::Issue => ItemKind::Issue,
            EntryKind::FailedApproach => ItemKind::FailedApproach,
            EntryKind::NextAction => ItemKind::NextAction,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: i64,
    pub title: String,
    pub description: String,
    pub status: Status,
    pub source: Source,
    pub confirmed: bool,
    pub is_current: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subtask {
    pub id: i64,
    pub task_id: i64,
    pub title: String,
    pub status: Status,
    pub source: Source,
    pub confirmed: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: i64,
    pub kind: EntryKind,
    /// `None` means project-wide.
    pub task_id: Option<i64>,
    pub text: String,
    pub source: Source,
    pub confirmed: bool,
    /// Only meaningful for issues.
    pub resolved: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Everything a checkpoint stores: the complete working state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub format: u32,
    pub tasks: Vec<Task>,
    pub subtasks: Vec<Subtask>,
    pub entries: Vec<Entry>,
}

// ---------------------------------------------------------------------------
// Input validation
// ---------------------------------------------------------------------------

fn check_common(field: &str, value: &str, max_chars: usize) -> Result<()> {
    if value.contains('\0') {
        return Err(Error::Invalid(format!(
            "{} contains an invalid (NUL) character.",
            field
        )));
    }
    let length = value.chars().count();
    if length > max_chars {
        return Err(Error::Invalid(format!(
            "{} is too long ({} characters; the limit is {}).",
            field, length, max_chars
        )));
    }
    Ok(())
}

/// A single-line, non-empty, trimmed title.
fn clean_title(field: &str, raw: &str) -> Result<String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(Error::Invalid(format!("The {} must not be empty.", field)));
    }
    if value.contains('\n') || value.contains('\r') {
        return Err(Error::Invalid(format!(
            "The {} must be a single line.",
            field
        )));
    }
    check_common(field, value, MAX_TITLE_CHARS)?;
    Ok(value.to_string())
}

/// Free text, trimmed. Newlines are allowed.
fn clean_text(field: &str, raw: &str, allow_empty: bool) -> Result<String> {
    let value = raw.trim();
    if value.is_empty() && !allow_empty {
        return Err(Error::Invalid(format!("The {} must not be empty.", field)));
    }
    check_common(field, value, MAX_TEXT_CHARS)?;
    Ok(value.to_string())
}

fn no_current_task() -> Error {
    Error::Invalid(
        "There is no current task.\n  \
         Create one with `freeloader task new \"...\"` or pick one with `freeloader task use <id>`."
            .to_string(),
    )
}

/// The "never complete work because an AI said so" rule.
fn require_confirmed_for_done(
    kind: ItemKind,
    id: i64,
    confirmed: bool,
    new_status: Status,
) -> Result<()> {
    if new_status == Status::Done && !confirmed {
        return Err(Error::Invalid(format!(
            "{} #{} was suggested by an AI and you have not confirmed it, so it cannot be marked done.\n  \
             Review it, run `freeloader confirm {} {}`, then mark it done yourself.",
            kind.command_name(),
            id,
            kind.command_name(),
            id
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Row mapping and fetch helpers
// ---------------------------------------------------------------------------

const TASK_COLS: &str =
    "id, title, description, status, source, confirmed, is_current, created_at, updated_at";
const SUBTASK_COLS: &str = "id, task_id, title, status, source, confirmed, created_at, updated_at";
const ENTRY_COLS: &str =
    "id, kind, task_id, text, source, confirmed, resolved, created_at, updated_at";

fn parse_col<T>(index: usize, raw: String, parse: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    match parse(&raw) {
        Some(value) => Ok(value),
        None => Err(rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            format!("unexpected value {:?} in the database", raw).into(),
        )),
    }
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: row.get(0)?,
        title: row.get(1)?,
        description: row.get(2)?,
        status: parse_col(3, row.get(3)?, Status::from_db)?,
        source: parse_col(4, row.get(4)?, Source::from_db)?,
        confirmed: row.get(5)?,
        is_current: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn subtask_from_row(row: &Row<'_>) -> rusqlite::Result<Subtask> {
    Ok(Subtask {
        id: row.get(0)?,
        task_id: row.get(1)?,
        title: row.get(2)?,
        status: parse_col(3, row.get(3)?, Status::from_db)?,
        source: parse_col(4, row.get(4)?, Source::from_db)?,
        confirmed: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn entry_from_row(row: &Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: row.get(0)?,
        kind: parse_col(1, row.get(1)?, EntryKind::from_db)?,
        task_id: row.get(2)?,
        text: row.get(3)?,
        source: parse_col(4, row.get(4)?, Source::from_db)?,
        confirmed: row.get(5)?,
        resolved: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn query_all<T>(
    conn: &Connection,
    sql: &str,
    mapper: fn(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut stmt = conn
        .prepare(sql)
        .db_ctx("could not read the project state")?;
    let rows = stmt
        .query_map([], mapper)
        .db_ctx("could not read the project state")?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.db_ctx("could not read the project state")?);
    }
    Ok(out)
}

fn fetch_task(conn: &Connection, id: i64) -> Result<Task> {
    let sql = format!("SELECT {} FROM tasks WHERE id = ?1", TASK_COLS);
    conn.query_row(&sql, params![id], task_from_row)
        .optional()
        .db_ctx("could not read the task")?
        .ok_or_else(|| {
            Error::NotFound(format!(
                "Task #{} does not exist.\n  Run `freeloader task list` to see your tasks.",
                id
            ))
        })
}

fn fetch_subtask(conn: &Connection, id: i64) -> Result<Subtask> {
    let sql = format!("SELECT {} FROM subtasks WHERE id = ?1", SUBTASK_COLS);
    conn.query_row(&sql, params![id], subtask_from_row)
        .optional()
        .db_ctx("could not read the subtask")?
        .ok_or_else(|| {
            Error::NotFound(format!(
                "Subtask #{} does not exist.\n  Run `freeloader status` to see the current subtasks.",
                id
            ))
        })
}

fn fetch_entry(conn: &Connection, id: i64) -> Result<Entry> {
    let sql = format!("SELECT {} FROM entries WHERE id = ?1", ENTRY_COLS);
    conn.query_row(&sql, params![id], entry_from_row)
        .optional()
        .db_ctx("could not read the entry")?
        .ok_or_else(|| {
            Error::NotFound(format!(
                "Entry #{} does not exist.\n  Run `freeloader status` to see recorded decisions, issues and failed approaches.",
                id
            ))
        })
}

pub fn current_task(conn: &Connection) -> Result<Option<Task>> {
    let sql = format!("SELECT {} FROM tasks WHERE is_current = 1", TASK_COLS);
    conn.query_row(&sql, [], task_from_row)
        .optional()
        .db_ctx("could not read the current task")
}

fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    conn.transaction().db_ctx("could not start a transaction")
}

fn commit(tx: Transaction<'_>) -> Result<()> {
    tx.commit()
        .db_ctx("could not save the change (nothing was changed)")
}

// ---------------------------------------------------------------------------
// Whole-state read / replace (used by status and checkpoints)
// ---------------------------------------------------------------------------

/// Read the complete working state, ordered by id.
pub fn load_state(conn: &Connection) -> Result<Snapshot> {
    Ok(Snapshot {
        format: SNAPSHOT_FORMAT,
        tasks: query_all(
            conn,
            &format!("SELECT {} FROM tasks ORDER BY id", TASK_COLS),
            task_from_row,
        )?,
        subtasks: query_all(
            conn,
            &format!("SELECT {} FROM subtasks ORDER BY id", SUBTASK_COLS),
            subtask_from_row,
        )?,
        entries: query_all(
            conn,
            &format!("SELECT {} FROM entries ORDER BY id", ENTRY_COLS),
            entry_from_row,
        )?,
    })
}

/// Replace the working state with `snapshot`. DESTRUCTIVE: callers must run this inside a
/// transaction that has already saved the current state somewhere (see `checkpoint::restore`).
/// Ids are restored exactly; SQLite's AUTOINCREMENT keeps counting past every id ever used,
/// so ids are never reused.
pub(crate) fn replace_state(conn: &Connection, snapshot: &Snapshot) -> Result<()> {
    for table in ["entries", "subtasks", "tasks"] {
        conn.execute(&format!("DELETE FROM {}", table), [])
            .db_ctx("could not clear the current state")?;
    }
    for t in &snapshot.tasks {
        conn.execute(
            "INSERT INTO tasks (id, title, description, status, source, confirmed, is_current, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                t.id,
                t.title,
                t.description,
                t.status.as_str(),
                t.source.as_str(),
                t.confirmed,
                t.is_current,
                t.created_at,
                t.updated_at
            ],
        )
        .db_ctx(format!("could not restore task #{}", t.id))?;
    }
    for s in &snapshot.subtasks {
        conn.execute(
            "INSERT INTO subtasks (id, task_id, title, status, source, confirmed, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                s.id,
                s.task_id,
                s.title,
                s.status.as_str(),
                s.source.as_str(),
                s.confirmed,
                s.created_at,
                s.updated_at
            ],
        )
        .db_ctx(format!("could not restore subtask #{}", s.id))?;
    }
    for e in &snapshot.entries {
        conn.execute(
            "INSERT INTO entries (id, kind, task_id, text, source, confirmed, resolved, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                e.id,
                e.kind.as_str(),
                e.task_id,
                e.text,
                e.source.as_str(),
                e.confirmed,
                e.resolved,
                e.created_at,
                e.updated_at
            ],
        )
        .db_ctx(format!("could not restore entry #{}", e.id))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

/// Create a task. It becomes the current task if there is none yet.
pub fn create_task(
    conn: &mut Connection,
    title: &str,
    description: &str,
    source: Source,
) -> Result<Task> {
    let title = clean_title("title", title)?;
    let description = clean_text("description", description, true)?;

    let tx = begin(conn)?;
    let has_current: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE is_current = 1)",
            [],
            |row| row.get(0),
        )
        .db_ctx("could not read the current task")?;
    tx.execute(
        "INSERT INTO tasks (title, description, status, source, confirmed, is_current) \
         VALUES (?1, ?2, 'todo', ?3, ?4, ?5)",
        params![
            title,
            description,
            source.as_str(),
            source.initially_confirmed(),
            !has_current
        ],
    )
    .db_ctx("could not create the task")?;
    let id = tx.last_insert_rowid();
    let task = fetch_task(&tx, id)?;
    commit(tx)?;
    Ok(task)
}

pub fn list_tasks(conn: &Connection) -> Result<Vec<Task>> {
    query_all(
        conn,
        &format!("SELECT {} FROM tasks ORDER BY id", TASK_COLS),
        task_from_row,
    )
}

/// Make `id` the current task (and clear the flag on the previous one).
pub fn set_current_task(conn: &mut Connection, id: i64) -> Result<Task> {
    let tx = begin(conn)?;
    fetch_task(&tx, id)?; // fail with NotFound before changing anything
    tx.execute("UPDATE tasks SET is_current = 0 WHERE is_current = 1", [])
        .db_ctx("could not change the current task")?;
    tx.execute("UPDATE tasks SET is_current = 1 WHERE id = ?1", params![id])
        .db_ctx("could not change the current task")?;
    let task = fetch_task(&tx, id)?;
    commit(tx)?;
    Ok(task)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStatusChange {
    pub task: Task,
    /// Subtasks of this task that are neither done nor abandoned.
    pub open_subtasks: usize,
}

/// Change a task's status. Marking it `done` requires that the user has confirmed the task.
pub fn set_task_status(conn: &mut Connection, id: i64, status: Status) -> Result<TaskStatusChange> {
    let tx = begin(conn)?;
    let task = fetch_task(&tx, id)?;
    require_confirmed_for_done(ItemKind::Task, id, task.confirmed, status)?;
    tx.execute(
        &format!(
            "UPDATE tasks SET status = ?1, updated_at = {} WHERE id = ?2",
            NOW
        ),
        params![status.as_str(), id],
    )
    .db_ctx("could not update the task")?;
    let open: i64 = tx
        .query_row(
            "SELECT count(*) FROM subtasks WHERE task_id = ?1 AND status NOT IN ('done', 'abandoned')",
            params![id],
            |row| row.get(0),
        )
        .db_ctx("could not read the subtasks")?;
    let task = fetch_task(&tx, id)?;
    commit(tx)?;
    Ok(TaskStatusChange {
        task,
        open_subtasks: open as usize,
    })
}

// ---------------------------------------------------------------------------
// Subtasks
// ---------------------------------------------------------------------------

/// Add a subtask to the current task.
pub fn add_subtask(conn: &mut Connection, title: &str, source: Source) -> Result<Subtask> {
    let title = clean_title("title", title)?;
    let tx = begin(conn)?;
    let task = current_task(&tx)?.ok_or_else(no_current_task)?;
    tx.execute(
        "INSERT INTO subtasks (task_id, title, status, source, confirmed) \
         VALUES (?1, ?2, 'todo', ?3, ?4)",
        params![task.id, title, source.as_str(), source.initially_confirmed()],
    )
    .db_ctx("could not create the subtask")?;
    let id = tx.last_insert_rowid();
    let subtask = fetch_subtask(&tx, id)?;
    commit(tx)?;
    Ok(subtask)
}

/// Change a subtask's status. Marking it `done` requires that the user has confirmed it.
pub fn set_subtask_status(conn: &mut Connection, id: i64, status: Status) -> Result<Subtask> {
    let tx = begin(conn)?;
    let subtask = fetch_subtask(&tx, id)?;
    require_confirmed_for_done(ItemKind::Subtask, id, subtask.confirmed, status)?;
    tx.execute(
        &format!(
            "UPDATE subtasks SET status = ?1, updated_at = {} WHERE id = ?2",
            NOW
        ),
        params![status.as_str(), id],
    )
    .db_ctx("could not update the subtask")?;
    let subtask = fetch_subtask(&tx, id)?;
    commit(tx)?;
    Ok(subtask)
}

// ---------------------------------------------------------------------------
// Decisions, issues, failed approaches, next actions
// ---------------------------------------------------------------------------

/// Record an entry.
/// * decisions are project-wide;
/// * issues and failed approaches attach to the current task when there is one;
/// * next actions need a current task and are appended (history is kept).
pub fn add_entry(
    conn: &mut Connection,
    kind: EntryKind,
    text: &str,
    source: Source,
) -> Result<Entry> {
    let text = clean_text("text", text, false)?;
    let tx = begin(conn)?;
    let current = current_task(&tx)?;
    let task_id: Option<i64> = match kind {
        EntryKind::Decision => None,
        EntryKind::NextAction => Some(
            current
                .as_ref()
                .map(|t| t.id)
                .ok_or_else(no_current_task)?,
        ),
        EntryKind::Issue | EntryKind::FailedApproach => current.as_ref().map(|t| t.id),
    };
    tx.execute(
        "INSERT INTO entries (kind, task_id, text, source, confirmed) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            kind.as_str(),
            task_id,
            text,
            source.as_str(),
            source.initially_confirmed()
        ],
    )
    .db_ctx("could not record the entry")?;
    let id = tx.last_insert_rowid();
    let entry = fetch_entry(&tx, id)?;
    commit(tx)?;
    Ok(entry)
}

/// Mark an issue as resolved. Idempotent. Only issues can be resolved.
pub fn resolve_issue(conn: &mut Connection, id: i64) -> Result<Entry> {
    let tx = begin(conn)?;
    let entry = fetch_entry(&tx, id)?;
    if entry.kind != EntryKind::Issue {
        return Err(Error::Invalid(format!(
            "Entry #{} is a {}, not an issue, so it cannot be resolved.",
            id,
            entry.kind.label()
        )));
    }
    if !entry.resolved {
        tx.execute(
            &format!(
                "UPDATE entries SET resolved = 1, updated_at = {} WHERE id = ?1",
                NOW
            ),
            params![id],
        )
        .db_ctx("could not resolve the issue")?;
    }
    let entry = fetch_entry(&tx, id)?;
    commit(tx)?;
    Ok(entry)
}

// ---------------------------------------------------------------------------
// Confirmation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    pub kind: ItemKind,
    pub id: i64,
    pub text: String,
    pub already_confirmed: bool,
}

/// Record that the user has reviewed an AI-suggested item and accepts it. Idempotent.
/// This confirms the *item*; it never changes a status.
pub fn confirm(conn: &mut Connection, kind: ItemKind, id: i64) -> Result<Confirmation> {
    let tx = begin(conn)?;
    let (table, text, already) = match kind {
        ItemKind::Task => {
            let t = fetch_task(&tx, id)?;
            ("tasks", t.title, t.confirmed)
        }
        ItemKind::Subtask => {
            let s = fetch_subtask(&tx, id)?;
            ("subtasks", s.title, s.confirmed)
        }
        _ => {
            let expected = match kind.entry_kind() {
                Some(k) => k,
                None => return Err(Error::Internal("entry kind expected".to_string())),
            };
            let e = fetch_entry(&tx, id)?;
            if e.kind != expected {
                return Err(Error::Invalid(format!(
                    "Entry #{} is a {}, not a {}.\n  Try: freeloader confirm {} {}",
                    id,
                    e.kind.label(),
                    expected.label(),
                    ItemKind::from(e.kind).command_name(),
                    id
                )));
            }
            ("entries", e.text, e.confirmed)
        }
    };
    if !already {
        tx.execute(
            &format!(
                "UPDATE {} SET confirmed = 1, updated_at = {} WHERE id = ?1",
                table, NOW
            ),
            params![id],
        )
        .db_ctx("could not confirm the item")?;
    }
    commit(tx)?;
    Ok(Confirmation {
        kind,
        id,
        text,
        already_confirmed: already,
    })
}

// ---------------------------------------------------------------------------
// Status model (pure, built from a snapshot so live status and `checkpoint show` agree)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewCounts {
    /// AI-suggested items the user has not confirmed yet.
    pub unconfirmed: usize,
    /// Items an AI claims are finished but the user has not verified.
    pub unverified_completions: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectStatus {
    pub current_task: Option<Task>,
    /// Subtasks of the current task.
    pub subtasks: Vec<Subtask>,
    /// Newest next action of the current task.
    pub next_action: Option<Entry>,
    pub decisions: Vec<Entry>,
    /// Unresolved issues: project-wide ones plus the current task's.
    pub open_issues: Vec<Entry>,
    /// Failed approaches: project-wide ones plus the current task's.
    pub failed_approaches: Vec<Entry>,
    /// Open tasks other than the current one.
    pub other_tasks: Vec<Task>,
    pub review: ReviewCounts,
}

impl ProjectStatus {
    pub fn from_state(state: &Snapshot) -> ProjectStatus {
        let current_task = state.tasks.iter().find(|t| t.is_current).cloned();
        let current_id = current_task.as_ref().map(|t| t.id);

        let subtasks: Vec<Subtask> = match current_id {
            Some(id) => state
                .subtasks
                .iter()
                .filter(|s| s.task_id == id)
                .cloned()
                .collect(),
            None => Vec::new(),
        };

        let in_scope = |e: &Entry| e.task_id.is_none() || e.task_id == current_id;

        let next_action = match current_id {
            Some(id) => state
                .entries
                .iter()
                .filter(|e| e.kind == EntryKind::NextAction && e.task_id == Some(id))
                .max_by_key(|e| e.id)
                .cloned(),
            None => None,
        };

        let mut decisions = Vec::new();
        let mut open_issues = Vec::new();
        let mut failed_approaches = Vec::new();
        for e in &state.entries {
            match e.kind {
                EntryKind::Decision => decisions.push(e.clone()),
                EntryKind::Issue => {
                    if !e.resolved && in_scope(e) {
                        open_issues.push(e.clone());
                    }
                }
                EntryKind::FailedApproach => {
                    if in_scope(e) {
                        failed_approaches.push(e.clone());
                    }
                }
                EntryKind::NextAction => {}
            }
        }

        let other_tasks: Vec<Task> = state
            .tasks
            .iter()
            .filter(|t| !t.is_current && t.status.is_open())
            .cloned()
            .collect();

        ProjectStatus {
            current_task,
            subtasks,
            next_action,
            decisions,
            open_issues,
            failed_approaches,
            other_tasks,
            review: review_counts(state),
        }
    }
}

fn review_counts(state: &Snapshot) -> ReviewCounts {
    let unconfirmed = state
        .tasks
        .iter()
        .filter(|t| !t.confirmed && t.status != Status::Abandoned)
        .count()
        + state
            .subtasks
            .iter()
            .filter(|s| !s.confirmed && s.status != Status::Abandoned)
            .count()
        + state
            .entries
            .iter()
            .filter(|e| !e.confirmed && !e.resolved)
            .count();
    let unverified_completions = state
        .tasks
        .iter()
        .filter(|t| t.status == Status::ClaimedDone)
        .count()
        + state
            .subtasks
            .iter()
            .filter(|s| s.status == Status::ClaimedDone)
            .count();
    ReviewCounts {
        unconfirmed,
        unverified_completions,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod test_support {
    use crate::db::{migrate, MIGRATIONS};
    use rusqlite::Connection;

    /// A fully migrated in-memory database with foreign keys on, like a real one.
    pub fn memory_db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        migrate(&mut conn, MIGRATIONS).unwrap();
        conn
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::memory_db;
    use super::*;

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {}", table), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn enums_serialize_to_the_same_strings_the_database_uses() {
        for s in Status::ALL {
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{}\"", s.as_str()));
            assert_eq!(Status::from_db(s.as_str()), Some(s));
        }
        for k in EntryKind::ALL {
            let json = serde_json::to_string(&k).unwrap();
            assert_eq!(json, format!("\"{}\"", k.as_str()));
            assert_eq!(EntryKind::from_db(k.as_str()), Some(k));
        }
        for s in [Source::User, Source::AiSuggested] {
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{}\"", s.as_str()));
            assert_eq!(Source::from_db(s.as_str()), Some(s));
        }
        assert_eq!(Status::from_db("finished"), None);
    }

    #[test]
    fn first_task_becomes_current_and_later_ones_do_not() {
        let mut conn = memory_db();
        let first = create_task(&mut conn, "  Build login  ", "", Source::User).unwrap();
        assert_eq!(first.title, "Build login");
        assert_eq!(first.status, Status::Todo);
        assert!(first.is_current);
        assert!(first.confirmed);
        assert_eq!(first.source, Source::User);

        let second = create_task(&mut conn, "Write docs", "for users", Source::User).unwrap();
        assert!(!second.is_current);
        assert_eq!(second.description, "for users");
        assert_eq!(current_task(&conn).unwrap().unwrap().id, first.id);
    }

    #[test]
    fn ai_suggested_tasks_start_unconfirmed() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "Refactor", "", Source::AiSuggested).unwrap();
        assert_eq!(task.source, Source::AiSuggested);
        assert!(!task.confirmed);
    }

    #[test]
    fn invalid_titles_are_rejected_and_nothing_is_stored() {
        let mut conn = memory_db();
        for bad in ["", "   ", "two\nlines", "nul\0byte"] {
            let err = create_task(&mut conn, bad, "", Source::User).unwrap_err();
            assert!(matches!(err, Error::Invalid(_)), "for {:?}", bad);
        }
        let too_long = "x".repeat(MAX_TITLE_CHARS + 1);
        assert!(matches!(
            create_task(&mut conn, &too_long, "", Source::User).unwrap_err(),
            Error::Invalid(_)
        ));
        let at_limit = "x".repeat(MAX_TITLE_CHARS);
        assert!(create_task(&mut conn, &at_limit, "", Source::User).is_ok());
        assert_eq!(count(&conn, "tasks"), 1);
    }

    #[test]
    fn a_too_long_description_is_rejected() {
        let mut conn = memory_db();
        let long = "d".repeat(MAX_TEXT_CHARS + 1);
        assert!(matches!(
            create_task(&mut conn, "ok", &long, Source::User).unwrap_err(),
            Error::Invalid(_)
        ));
        assert_eq!(count(&conn, "tasks"), 0);
    }

    #[test]
    fn task_status_updates_and_missing_ids_are_clean_errors() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "A", "", Source::User).unwrap();
        let change = set_task_status(&mut conn, task.id, Status::InProgress).unwrap();
        assert_eq!(change.task.status, Status::InProgress);
        assert_eq!(change.open_subtasks, 0);

        let err = set_task_status(&mut conn, 999, Status::Done).unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
        assert!(err.to_string().contains("#999"));
        assert_eq!(
            list_tasks(&conn).unwrap()[0].status,
            Status::InProgress,
            "existing data must be untouched"
        );
    }

    #[test]
    fn an_unconfirmed_ai_task_cannot_be_marked_done_until_confirmed() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "AI idea", "", Source::AiSuggested).unwrap();

        let err = set_task_status(&mut conn, task.id, Status::Done).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        assert!(err.to_string().contains("freeloader confirm task"));
        assert_eq!(list_tasks(&conn).unwrap()[0].status, Status::Todo);

        confirm(&mut conn, ItemKind::Task, task.id).unwrap();
        let change = set_task_status(&mut conn, task.id, Status::Done).unwrap();
        assert_eq!(change.task.status, Status::Done);
    }

    #[test]
    fn claimed_done_is_recorded_but_is_not_done() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "AI idea", "", Source::AiSuggested).unwrap();
        let change = set_task_status(&mut conn, task.id, Status::ClaimedDone).unwrap();
        assert_eq!(change.task.status, Status::ClaimedDone);
        assert_ne!(change.task.status, Status::Done);
        let status = ProjectStatus::from_state(&load_state(&conn).unwrap());
        assert_eq!(status.review.unverified_completions, 1);
    }

    #[test]
    fn marking_a_task_done_reports_open_subtasks() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "A", "", Source::User).unwrap();
        let s1 = add_subtask(&mut conn, "one", Source::User).unwrap();
        add_subtask(&mut conn, "two", Source::User).unwrap();
        set_subtask_status(&mut conn, s1.id, Status::Done).unwrap();
        let change = set_task_status(&mut conn, task.id, Status::Done).unwrap();
        assert_eq!(change.open_subtasks, 1);
    }

    #[test]
    fn switching_the_current_task_keeps_exactly_one() {
        let mut conn = memory_db();
        let a = create_task(&mut conn, "A", "", Source::User).unwrap();
        let b = create_task(&mut conn, "B", "", Source::User).unwrap();
        set_current_task(&mut conn, b.id).unwrap();
        let tasks = list_tasks(&conn).unwrap();
        assert_eq!(tasks.iter().filter(|t| t.is_current).count(), 1);
        assert!(tasks.iter().find(|t| t.id == b.id).unwrap().is_current);
        assert!(!tasks.iter().find(|t| t.id == a.id).unwrap().is_current);
    }

    #[test]
    fn switching_to_a_missing_task_changes_nothing() {
        let mut conn = memory_db();
        let a = create_task(&mut conn, "A", "", Source::User).unwrap();
        let err = set_current_task(&mut conn, 42).unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
        assert_eq!(current_task(&conn).unwrap().unwrap().id, a.id);
    }

    #[test]
    fn subtasks_need_a_current_task() {
        let mut conn = memory_db();
        let err = add_subtask(&mut conn, "orphan", Source::User).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        assert!(err.to_string().contains("task new"));
        assert_eq!(count(&conn, "subtasks"), 0);
    }

    #[test]
    fn subtasks_attach_to_the_current_task_and_follow_the_done_rule() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "A", "", Source::User).unwrap();
        let mine = add_subtask(&mut conn, "mine", Source::User).unwrap();
        let theirs = add_subtask(&mut conn, "ai", Source::AiSuggested).unwrap();
        assert_eq!(mine.task_id, task.id);
        assert!(mine.confirmed);
        assert!(!theirs.confirmed);

        assert!(set_subtask_status(&mut conn, mine.id, Status::Done).is_ok());
        let err = set_subtask_status(&mut conn, theirs.id, Status::Done).unwrap_err();
        assert!(err.to_string().contains("freeloader confirm subtask"));
        assert!(matches!(
            set_subtask_status(&mut conn, 77, Status::Done).unwrap_err(),
            Error::NotFound(_)
        ));
    }

    #[test]
    fn decisions_are_project_wide_and_issues_attach_to_the_current_task() {
        let mut conn = memory_db();
        let decision = add_entry(&mut conn, EntryKind::Decision, "Use SQLite", Source::User).unwrap();
        assert_eq!(decision.task_id, None);

        // No current task yet: issues are project-wide.
        let early = add_entry(&mut conn, EntryKind::Issue, "flaky CI", Source::User).unwrap();
        assert_eq!(early.task_id, None);

        let task = create_task(&mut conn, "A", "", Source::User).unwrap();
        let issue = add_entry(&mut conn, EntryKind::Issue, "bug", Source::User).unwrap();
        let failed =
            add_entry(&mut conn, EntryKind::FailedApproach, "tried X", Source::AiSuggested).unwrap();
        assert_eq!(issue.task_id, Some(task.id));
        assert_eq!(failed.task_id, Some(task.id));
        assert!(!failed.confirmed);
    }

    #[test]
    fn next_actions_need_a_current_task_and_history_is_kept() {
        let mut conn = memory_db();
        let err = add_entry(&mut conn, EntryKind::NextAction, "do it", Source::User).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));

        create_task(&mut conn, "A", "", Source::User).unwrap();
        add_entry(&mut conn, EntryKind::NextAction, "first", Source::User).unwrap();
        add_entry(&mut conn, EntryKind::NextAction, "second", Source::AiSuggested).unwrap();

        assert_eq!(count(&conn, "entries"), 2, "old next actions are kept");
        let status = ProjectStatus::from_state(&load_state(&conn).unwrap());
        assert_eq!(status.next_action.unwrap().text, "second");
    }

    #[test]
    fn blank_entry_text_is_rejected() {
        let mut conn = memory_db();
        for bad in ["", "  \n "] {
            assert!(matches!(
                add_entry(&mut conn, EntryKind::Decision, bad, Source::User).unwrap_err(),
                Error::Invalid(_)
            ));
        }
        assert_eq!(count(&conn, "entries"), 0);
    }

    #[test]
    fn only_issues_can_be_resolved_and_resolving_is_idempotent() {
        let mut conn = memory_db();
        let issue = add_entry(&mut conn, EntryKind::Issue, "bug", Source::User).unwrap();
        let decision = add_entry(&mut conn, EntryKind::Decision, "d", Source::User).unwrap();

        assert!(resolve_issue(&mut conn, issue.id).unwrap().resolved);
        assert!(resolve_issue(&mut conn, issue.id).unwrap().resolved);
        assert!(matches!(
            resolve_issue(&mut conn, decision.id).unwrap_err(),
            Error::Invalid(_)
        ));
        assert!(matches!(
            resolve_issue(&mut conn, 500).unwrap_err(),
            Error::NotFound(_)
        ));
    }

    #[test]
    fn confirm_works_for_each_kind_is_idempotent_and_checks_the_kind() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "T", "", Source::AiSuggested).unwrap();
        let sub = add_subtask(&mut conn, "S", Source::AiSuggested).unwrap();
        let decision = add_entry(&mut conn, EntryKind::Decision, "D", Source::AiSuggested).unwrap();
        let issue = add_entry(&mut conn, EntryKind::Issue, "I", Source::AiSuggested).unwrap();

        let c = confirm(&mut conn, ItemKind::Task, task.id).unwrap();
        assert!(!c.already_confirmed);
        assert_eq!(c.text, "T");
        assert!(confirm(&mut conn, ItemKind::Task, task.id).unwrap().already_confirmed);
        confirm(&mut conn, ItemKind::Subtask, sub.id).unwrap();
        confirm(&mut conn, ItemKind::Decision, decision.id).unwrap();

        // Wrong kind: the entry is an issue, not a decision.
        let err = confirm(&mut conn, ItemKind::Decision, issue.id).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        assert!(err.to_string().contains("confirm issue"));
        assert!(!fetch_entry(&conn, issue.id).unwrap().confirmed);

        assert!(matches!(
            confirm(&mut conn, ItemKind::Subtask, 999).unwrap_err(),
            Error::NotFound(_)
        ));
    }

    #[test]
    fn confirming_never_changes_a_status() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "T", "", Source::AiSuggested).unwrap();
        set_task_status(&mut conn, task.id, Status::ClaimedDone).unwrap();
        confirm(&mut conn, ItemKind::Task, task.id).unwrap();
        assert_eq!(list_tasks(&conn).unwrap()[0].status, Status::ClaimedDone);
    }

    #[test]
    fn the_database_itself_rejects_rule_violations() {
        let conn = memory_db();
        // user items must be confirmed
        assert!(conn
            .execute(
                "INSERT INTO tasks (title, source, confirmed) VALUES ('a', 'user', 0)",
                []
            )
            .is_err());
        // unconfirmed items cannot be done
        assert!(conn
            .execute(
                "INSERT INTO tasks (title, status, source, confirmed) VALUES ('a', 'done', 'ai_suggested', 0)",
                []
            )
            .is_err());
        // unknown status
        assert!(conn
            .execute(
                "INSERT INTO tasks (title, status, source, confirmed) VALUES ('a', 'finished', 'user', 1)",
                []
            )
            .is_err());
        // only one current task
        conn.execute(
            "INSERT INTO tasks (title, source, confirmed, is_current) VALUES ('a', 'user', 1, 1)",
            [],
        )
        .unwrap();
        assert!(conn
            .execute(
                "INSERT INTO tasks (title, source, confirmed, is_current) VALUES ('b', 'user', 1, 1)",
                []
            )
            .is_err());
        // orphan subtask
        assert!(conn
            .execute(
                "INSERT INTO subtasks (task_id, title, source, confirmed) VALUES (99, 'x', 'user', 1)",
                []
            )
            .is_err());
    }

    #[test]
    fn project_status_groups_and_scopes_the_state() {
        let mut conn = memory_db();
        let a = create_task(&mut conn, "A", "", Source::User).unwrap();
        let b = create_task(&mut conn, "B", "", Source::AiSuggested).unwrap();
        add_subtask(&mut conn, "a1", Source::User).unwrap();
        add_subtask(&mut conn, "a2", Source::AiSuggested).unwrap();
        add_entry(&mut conn, EntryKind::Decision, "dec", Source::User).unwrap();
        let open = add_entry(&mut conn, EntryKind::Issue, "open", Source::User).unwrap();
        let done = add_entry(&mut conn, EntryKind::Issue, "done", Source::User).unwrap();
        resolve_issue(&mut conn, done.id).unwrap();
        add_entry(&mut conn, EntryKind::FailedApproach, "nope", Source::User).unwrap();

        let status = ProjectStatus::from_state(&load_state(&conn).unwrap());
        assert_eq!(status.current_task.as_ref().unwrap().id, a.id);
        assert_eq!(status.subtasks.len(), 2);
        assert_eq!(status.decisions.len(), 1);
        assert_eq!(status.open_issues.len(), 1);
        assert_eq!(status.open_issues[0].id, open.id);
        assert_eq!(status.failed_approaches.len(), 1);
        assert_eq!(status.other_tasks.len(), 1);
        assert_eq!(status.other_tasks[0].id, b.id);
        // unconfirmed: task B, subtask a2
        assert_eq!(status.review.unconfirmed, 2);
        assert_eq!(status.review.unverified_completions, 0);

        // Scope follows the current task.
        set_current_task(&mut conn, b.id).unwrap();
        let status = ProjectStatus::from_state(&load_state(&conn).unwrap());
        assert!(status.subtasks.is_empty());
        assert!(status.open_issues.is_empty());
        assert!(status.failed_approaches.is_empty());
        assert_eq!(status.decisions.len(), 1, "decisions are project-wide");
    }

    #[test]
    fn status_of_an_empty_project_is_empty() {
        let conn = memory_db();
        let status = ProjectStatus::from_state(&load_state(&conn).unwrap());
        assert!(status.current_task.is_none());
        assert!(status.subtasks.is_empty());
        assert!(status.next_action.is_none());
        assert_eq!(status.review.unconfirmed, 0);
    }

    #[test]
    fn load_state_round_trips_through_json() {
        let mut conn = memory_db();
        create_task(&mut conn, "A", "desc", Source::User).unwrap();
        add_subtask(&mut conn, "s", Source::AiSuggested).unwrap();
        add_entry(&mut conn, EntryKind::NextAction, "n", Source::User).unwrap();
        let state = load_state(&conn).unwrap();
        let json = serde_json::to_string(&state).unwrap();
        let back: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
    }
}
