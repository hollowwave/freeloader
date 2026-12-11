//! Persistent, append-only checkpoints.
//!
//! A checkpoint is an immutable JSON snapshot of the whole working state (tasks, subtasks,
//! entries). The database refuses to UPDATE or DELETE checkpoint rows (see migration 2).
//!
//! Restoring never loses anything. In ONE transaction it
//!   1. saves the current state as an automatic backup checkpoint,
//!   2. replaces the working state with the chosen snapshot,
//!   3. verifies the result matches the snapshot exactly,
//!   4. records the restore itself as a new checkpoint.
//! If any step fails the transaction rolls back and nothing has changed.

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::{DbContext, Error, Result};
use crate::state::{self, Snapshot, SNAPSHOT_FORMAT};

pub const MAX_MESSAGE_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointInfo {
    pub id: i64,
    pub created_at: String,
    pub message: String,
    /// Set when this checkpoint was created by restoring an earlier one.
    pub restored_from: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreOutcome {
    /// The checkpoint that was restored.
    pub restored_from: i64,
    /// Checkpoint holding the state as it was just before the restore.
    pub backup_id: i64,
    /// Checkpoint recording the restore itself.
    pub new_id: i64,
}

const INFO_COLS: &str = "id, created_at, message, restored_from";

fn info_from_row(row: &Row<'_>) -> rusqlite::Result<CheckpointInfo> {
    Ok(CheckpointInfo {
        id: row.get(0)?,
        created_at: row.get(1)?,
        message: row.get(2)?,
        restored_from: row.get(3)?,
    })
}

fn clean_message(raw: &str) -> Result<String> {
    let value = raw.trim();
    if value.contains('\n') || value.contains('\r') || value.contains('\0') {
        return Err(Error::Invalid(
            "The checkpoint message must be a single line of plain text.".to_string(),
        ));
    }
    let length = value.chars().count();
    if length > MAX_MESSAGE_CHARS {
        return Err(Error::Invalid(format!(
            "The checkpoint message is too long ({} characters; the limit is {}).",
            length, MAX_MESSAGE_CHARS
        )));
    }
    Ok(value.to_string())
}

fn not_found(id: i64) -> Error {
    Error::NotFound(format!(
        "Checkpoint #{} does not exist.\n  Run `freeloader checkpoint list` to see saved checkpoints.",
        id
    ))
}

fn fetch_info(conn: &Connection, id: i64) -> Result<CheckpointInfo> {
    let sql = format!("SELECT {} FROM checkpoints WHERE id = ?1", INFO_COLS);
    conn.query_row(&sql, params![id], info_from_row)
        .optional()
        .db_ctx("could not read the checkpoint")?
        .ok_or_else(|| not_found(id))
}

/// Insert a checkpoint row. Works on a plain connection or inside a transaction.
fn insert(
    conn: &Connection,
    message: &str,
    snapshot: &Snapshot,
    restored_from: Option<i64>,
) -> Result<CheckpointInfo> {
    let json = serde_json::to_string(snapshot).map_err(|e| {
        Error::Internal(format!("could not serialize the checkpoint: {}", e))
    })?;
    conn.execute(
        "INSERT INTO checkpoints (message, snapshot, restored_from) VALUES (?1, ?2, ?3)",
        params![message, json, restored_from],
    )
    .db_ctx("could not save the checkpoint")?;
    let id = conn.last_insert_rowid();
    fetch_info(conn, id)
}

/// Save the current state as a new checkpoint. Always adds; never replaces.
pub fn save(conn: &mut Connection, message: &str) -> Result<CheckpointInfo> {
    let message = clean_message(message)?;
    let tx = conn
        .transaction()
        .db_ctx("could not start a transaction")?;
    let state = state::load_state(&tx)?;
    let info = insert(&tx, &message, &state, None)?;
    tx.commit()
        .db_ctx("could not save the checkpoint (nothing was changed)")?;
    Ok(info)
}

/// All checkpoints, newest first.
pub fn list(conn: &Connection) -> Result<Vec<CheckpointInfo>> {
    let sql = format!("SELECT {} FROM checkpoints ORDER BY id DESC", INFO_COLS);
    let mut stmt = conn
        .prepare(&sql)
        .db_ctx("could not list checkpoints")?;
    let rows = stmt
        .query_map([], info_from_row)
        .db_ctx("could not list checkpoints")?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.db_ctx("could not list checkpoints")?);
    }
    Ok(out)
}

/// The newest checkpoint, if any.
pub fn latest(conn: &Connection) -> Result<Option<CheckpointInfo>> {
    let sql = format!(
        "SELECT {} FROM checkpoints ORDER BY id DESC LIMIT 1",
        INFO_COLS
    );
    conn.query_row(&sql, [], info_from_row)
        .optional()
        .db_ctx("could not read the latest checkpoint")
}

/// Read a checkpoint and its snapshot (read-only inspection).
pub fn load(conn: &Connection, id: i64) -> Result<(CheckpointInfo, Snapshot)> {
    let sql = format!(
        "SELECT {}, snapshot FROM checkpoints WHERE id = ?1",
        INFO_COLS
    );
    let row = conn
        .query_row(&sql, params![id], |row| {
            Ok((info_from_row(row)?, row.get::<_, String>(4)?))
        })
        .optional()
        .db_ctx("could not read the checkpoint")?;
    let (info, json) = row.ok_or_else(|| not_found(id))?;

    let snapshot: Snapshot = serde_json::from_str(&json).map_err(|e| {
        Error::Invalid(format!(
            "Checkpoint #{} is damaged and cannot be read ({}).\n  Nothing was changed.",
            id, e
        ))
    })?;
    if snapshot.format != SNAPSHOT_FORMAT {
        return Err(Error::Invalid(format!(
            "Checkpoint #{} uses snapshot format {}, which this build of FREELOADER does not understand.\n  \
             Nothing was changed. Install a newer FREELOADER to read it.",
            id, snapshot.format
        )));
    }
    Ok((info, snapshot))
}

/// Restore checkpoint `id` as the working state. See the module docs for the guarantees.
pub fn restore(conn: &mut Connection, id: i64) -> Result<RestoreOutcome> {
    let tx = conn
        .transaction()
        .db_ctx("could not start a transaction")?;

    let (_info, target) = load(&tx, id)?;
    let current = state::load_state(&tx)?;
    let backup = insert(
        &tx,
        &format!("Automatic backup before restoring checkpoint #{}", id),
        &current,
        None,
    )?;

    state::replace_state(&tx, &target)?;

    let after = state::load_state(&tx)?;
    if after != target {
        return Err(Error::Internal(
            "the restored state does not match the checkpoint; nothing was changed".to_string(),
        ));
    }
    let restored = insert(
        &tx,
        &format!("Restored from checkpoint #{}", id),
        &after,
        Some(id),
    )?;

    tx.commit()
        .db_ctx("could not complete the restore (nothing was changed)")?;
    Ok(RestoreOutcome {
        restored_from: id,
        backup_id: backup.id,
        new_id: restored.id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_support::memory_db;
    use crate::state::{
        add_entry, add_subtask, confirm, create_task, list_tasks, load_state, set_task_status,
        EntryKind, ItemKind, Source, Status, Task,
    };

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {}", table), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn save_creates_a_checkpoint_containing_the_state() {
        let mut conn = memory_db();
        create_task(&mut conn, "A", "", Source::User).unwrap();
        add_subtask(&mut conn, "s", Source::AiSuggested).unwrap();

        let info = save(&mut conn, "  first save  ").unwrap();
        assert_eq!(info.message, "first save");
        assert_eq!(info.restored_from, None);

        let (loaded_info, snapshot) = load(&conn, info.id).unwrap();
        assert_eq!(loaded_info, info);
        assert_eq!(snapshot, load_state(&conn).unwrap());
        assert_eq!(snapshot.tasks.len(), 1);
        assert_eq!(snapshot.subtasks.len(), 1);
    }

    #[test]
    fn saving_an_empty_project_works() {
        let mut conn = memory_db();
        let info = save(&mut conn, "").unwrap();
        let (_, snapshot) = load(&conn, info.id).unwrap();
        assert!(snapshot.tasks.is_empty());
    }

    #[test]
    fn every_save_adds_history_and_old_snapshots_never_change() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "A", "", Source::User).unwrap();
        let first = save(&mut conn, "one").unwrap();
        let (_, first_before) = load(&conn, first.id).unwrap();

        set_task_status(&mut conn, task.id, Status::InProgress).unwrap();
        add_entry(&mut conn, EntryKind::Decision, "use sqlite", Source::User).unwrap();
        let second = save(&mut conn, "two").unwrap();
        let third = save(&mut conn, "three, no changes").unwrap();

        assert!(first.id < second.id && second.id < third.id);
        let ids: Vec<i64> = list(&conn).unwrap().iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![third.id, second.id, first.id], "newest first");

        let (_, first_after) = load(&conn, first.id).unwrap();
        assert_eq!(first_after, first_before, "old checkpoints are immutable");
        assert_eq!(first_after.tasks[0].status, Status::Todo);
        let (_, second_snapshot) = load(&conn, second.id).unwrap();
        assert_eq!(second_snapshot.tasks[0].status, Status::InProgress);
        assert_eq!(latest(&conn).unwrap().unwrap().id, third.id);
    }

    #[test]
    fn the_database_refuses_to_modify_or_delete_checkpoints() {
        let mut conn = memory_db();
        let info = save(&mut conn, "keep").unwrap();
        assert!(conn
            .execute("UPDATE checkpoints SET message = 'changed'", [])
            .is_err());
        assert!(conn.execute("DELETE FROM checkpoints", []).is_err());
        assert_eq!(fetch_info(&conn, info.id).unwrap().message, "keep");
        assert_eq!(count(&conn, "checkpoints"), 1);
    }

    #[test]
    fn bad_messages_are_rejected_and_nothing_is_saved() {
        let mut conn = memory_db();
        assert!(matches!(
            save(&mut conn, "two\nlines").unwrap_err(),
            Error::Invalid(_)
        ));
        let long = "m".repeat(MAX_MESSAGE_CHARS + 1);
        assert!(matches!(save(&mut conn, &long).unwrap_err(), Error::Invalid(_)));
        assert_eq!(count(&conn, "checkpoints"), 0);
    }

    #[test]
    fn missing_checkpoints_are_clean_errors() {
        let mut conn = memory_db();
        assert!(matches!(load(&conn, 9).unwrap_err(), Error::NotFound(_)));
        assert!(matches!(
            restore(&mut conn, 9).unwrap_err(),
            Error::NotFound(_)
        ));
        assert_eq!(count(&conn, "checkpoints"), 0, "a failed restore adds nothing");
        assert!(latest(&conn).unwrap().is_none());
        assert!(list(&conn).unwrap().is_empty());
    }

    #[test]
    fn restore_reverts_the_state_but_keeps_all_history() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "A", "", Source::User).unwrap();
        add_subtask(&mut conn, "s1", Source::User).unwrap();
        let saved = save(&mut conn, "good state").unwrap();
        let (_, good_state) = load(&conn, saved.id).unwrap();

        // Work continues after the checkpoint.
        set_task_status(&mut conn, task.id, Status::Done).unwrap();
        add_subtask(&mut conn, "s2", Source::User).unwrap();
        let extra = create_task(&mut conn, "B", "", Source::AiSuggested).unwrap();
        let before_restore = load_state(&conn).unwrap();

        let outcome = restore(&mut conn, saved.id).unwrap();

        // Working state equals the checkpoint again.
        assert_eq!(load_state(&conn).unwrap(), good_state);
        assert!(list_tasks(&conn).unwrap().iter().all(|t| t.id != extra.id));

        // Nothing was lost: the pre-restore state is its own checkpoint.
        let (backup_info, backup) = load(&conn, outcome.backup_id).unwrap();
        assert_eq!(backup, before_restore);
        assert!(backup_info.message.contains("Automatic backup"));

        let (new_info, recorded) = load(&conn, outcome.new_id).unwrap();
        assert_eq!(new_info.restored_from, Some(saved.id));
        assert_eq!(recorded, good_state);

        // Original checkpoint untouched; history grew by exactly two.
        assert_eq!(load(&conn, saved.id).unwrap().1, good_state);
        assert_eq!(count(&conn, "checkpoints"), 3);
        assert_eq!(outcome.restored_from, saved.id);
    }

    #[test]
    fn a_restored_state_is_fully_usable_and_ids_are_not_reused() {
        let mut conn = memory_db();
        create_task(&mut conn, "A", "", Source::User).unwrap();
        let saved = save(&mut conn, "base").unwrap();
        let later = create_task(&mut conn, "B", "", Source::User).unwrap();
        assert!(later.id > 1);

        restore(&mut conn, saved.id).unwrap();
        let fresh = create_task(&mut conn, "C", "", Source::User).unwrap();
        assert!(fresh.id > later.id, "ids must never be reused after a restore");

        // The restored current task is still the only current one and can be edited.
        let tasks = list_tasks(&conn).unwrap();
        assert_eq!(tasks.iter().filter(|t| t.is_current).count(), 1);
        assert!(set_task_status(&mut conn, 1, Status::InProgress).is_ok());
    }

    #[test]
    fn restoring_a_checkpoint_that_was_itself_a_restore_works() {
        let mut conn = memory_db();
        create_task(&mut conn, "A", "", Source::User).unwrap();
        let one = save(&mut conn, "one").unwrap();
        create_task(&mut conn, "B", "", Source::User).unwrap();
        let outcome = restore(&mut conn, one.id).unwrap();
        // Go "forward" again: restore the automatic backup.
        restore(&mut conn, outcome.backup_id).unwrap();
        assert_eq!(list_tasks(&conn).unwrap().len(), 2);
    }

    #[test]
    fn a_damaged_snapshot_fails_cleanly_without_changing_anything() {
        let mut conn = memory_db();
        create_task(&mut conn, "A", "", Source::User).unwrap();
        conn.execute(
            "INSERT INTO checkpoints (message, snapshot) VALUES ('broken', 'this is not json')",
            [],
        )
        .unwrap();
        let broken_id = conn.last_insert_rowid();
        let state_before = load_state(&conn).unwrap();
        let checkpoints_before = count(&conn, "checkpoints");

        assert!(matches!(
            load(&conn, broken_id).unwrap_err(),
            Error::Invalid(_)
        ));
        let err = restore(&mut conn, broken_id).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        assert!(err.to_string().contains("damaged"));

        assert_eq!(load_state(&conn).unwrap(), state_before);
        assert_eq!(count(&conn, "checkpoints"), checkpoints_before);
    }

    #[test]
    fn a_snapshot_from_a_newer_format_is_refused() {
        let mut conn = memory_db();
        let mut snapshot = load_state(&conn).unwrap();
        snapshot.format = SNAPSHOT_FORMAT + 1;
        let json = serde_json::to_string(&snapshot).unwrap();
        conn.execute(
            "INSERT INTO checkpoints (message, snapshot) VALUES ('future', ?1)",
            params![json],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        let err = restore(&mut conn, id).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
        assert!(err.to_string().contains("newer"));
    }

    #[test]
    fn a_snapshot_that_breaks_the_rules_rolls_the_whole_restore_back() {
        let mut conn = memory_db();
        create_task(&mut conn, "keep me", "", Source::User).unwrap();
        let state_before = load_state(&conn).unwrap();

        // Valid JSON, but the task is "done" while unconfirmed: the database must refuse it.
        let bad = Snapshot {
            format: SNAPSHOT_FORMAT,
            tasks: vec![Task {
                id: 50,
                title: "cheat".to_string(),
                description: String::new(),
                status: Status::Done,
                source: Source::AiSuggested,
                confirmed: false,
                is_current: false,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            }],
            subtasks: Vec::new(),
            entries: Vec::new(),
        };
        let json = serde_json::to_string(&bad).unwrap();
        conn.execute(
            "INSERT INTO checkpoints (message, snapshot) VALUES ('rule breaker', ?1)",
            params![json],
        )
        .unwrap();
        let bad_id = conn.last_insert_rowid();
        let checkpoints_before = count(&conn, "checkpoints");

        let err = restore(&mut conn, bad_id).unwrap_err();
        assert!(matches!(err, Error::Db { .. }), "got: {err}");
        assert_eq!(load_state(&conn).unwrap(), state_before, "state untouched");
        assert_eq!(
            count(&conn, "checkpoints"),
            checkpoints_before,
            "no backup or restore checkpoint left behind"
        );
    }

    #[test]
    fn provenance_survives_a_checkpoint_round_trip() {
        let mut conn = memory_db();
        let task = create_task(&mut conn, "T", "", Source::AiSuggested).unwrap();
        set_task_status(&mut conn, task.id, Status::ClaimedDone).unwrap();
        let saved = save(&mut conn, "").unwrap();
        confirm(&mut conn, ItemKind::Task, task.id).unwrap();
        set_task_status(&mut conn, task.id, Status::Done).unwrap();

        restore(&mut conn, saved.id).unwrap();
        let restored = &list_tasks(&conn).unwrap()[0];
        assert_eq!(restored.status, Status::ClaimedDone);
        assert_eq!(restored.source, Source::AiSuggested);
        assert!(!restored.confirmed);
    }
}
