//! Integration tests for tasks, provenance and checkpoints against real database files
//! in temporary directories. Each "session" opens the database fresh, then drops it.

use std::fs;
use std::path::{Path, PathBuf};

use freeloader::checkpoint;
use freeloader::db::{migrate, Database, MIGRATIONS};
use freeloader::init::init_project;
use freeloader::state::{
    self, EntryKind, ItemKind, ProjectStatus, Source, Status,
};
use freeloader::Error;
use tempfile::tempdir;

fn db_path(root: &Path) -> PathBuf {
    root.join(".freeloader").join("state.db")
}

fn initialized() -> tempfile::TempDir {
    let dir = tempdir().unwrap();
    init_project(dir.path()).unwrap();
    dir
}

#[test]
fn a_fresh_init_creates_the_task_tables() {
    let dir = initialized();
    let db = Database::open_existing(&db_path(dir.path())).unwrap();
    assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
    assert!(state::load_state(db.connection()).unwrap().tasks.is_empty());
    assert!(checkpoint::list(db.connection()).unwrap().is_empty());
}

#[test]
fn state_and_checkpoints_survive_closing_and_reopening() {
    let dir = initialized();
    let path = db_path(dir.path());

    // Session 1: build up state, checkpoint, keep working, then close.
    let (checkpoint_id, state_at_checkpoint) = {
        let mut db = Database::open_existing(&path).unwrap();
        let conn = db.connection_mut();
        let task = state::create_task(conn, "Build login", "OAuth", Source::User).unwrap();
        state::add_subtask(conn, "Schema", Source::User).unwrap();
        state::add_subtask(conn, "Routes", Source::AiSuggested).unwrap();
        state::add_entry(conn, EntryKind::Decision, "Use SQLite", Source::User).unwrap();
        state::add_entry(conn, EntryKind::NextAction, "Write tests", Source::AiSuggested).unwrap();
        let info = checkpoint::save(conn, "end of day").unwrap();
        let at_checkpoint = state::load_state(conn).unwrap();

        state::set_task_status(conn, task.id, Status::InProgress).unwrap();
        (info.id, at_checkpoint)
    };

    // Session 2: everything is still there.
    let mut db = Database::open_existing(&path).unwrap();
    let current = state::load_state(db.connection()).unwrap();
    assert_eq!(current.tasks[0].status, Status::InProgress, "later work persisted");
    assert_eq!(current.subtasks.len(), 2);
    assert_eq!(current.entries.len(), 2);

    let (info, snapshot) = checkpoint::load(db.connection(), checkpoint_id).unwrap();
    assert_eq!(info.message, "end of day");
    assert_eq!(snapshot, state_at_checkpoint, "checkpoint is exactly as saved");
    assert_eq!(snapshot.tasks[0].status, Status::Todo);

    // Session 2 can restore it, and a Session 3 sees the restored state.
    let outcome = checkpoint::restore(db.connection_mut(), checkpoint_id).unwrap();
    drop(db);
    let db = Database::open_existing(&path).unwrap();
    assert_eq!(state::load_state(db.connection()).unwrap(), state_at_checkpoint);
    assert_eq!(checkpoint::list(db.connection()).unwrap().len(), 3);
    assert_eq!(checkpoint::latest(db.connection()).unwrap().unwrap().id, outcome.new_id);
}

#[test]
fn a_slice_1_database_is_upgraded_in_place_without_losing_data() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join(".freeloader")).unwrap();
    let path = db_path(dir.path());

    // Build a database exactly as the baseline migration alone would have made it.
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        migrate(&mut conn, &MIGRATIONS[..1]).unwrap();
        conn.execute("INSERT INTO meta (key, value) VALUES ('marker', 'from-slice-1')", [])
            .unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1);
    }

    let mut db = Database::open_existing(&path).unwrap();
    assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
    assert_eq!(db.meta("marker").unwrap(), Some("from-slice-1".to_string()));
    assert!(db.meta("created_at").unwrap().is_some());
    // The new tables work straight away.
    state::create_task(db.connection_mut(), "after upgrade", "", Source::User).unwrap();
}

#[test]
fn ai_claims_never_complete_work_even_across_sessions() {
    let dir = initialized();
    let path = db_path(dir.path());

    {
        let mut db = Database::open_existing(&path).unwrap();
        let conn = db.connection_mut();
        state::create_task(conn, "Feature", "", Source::User).unwrap();
        let sub = state::add_subtask(conn, "AI-proposed step", Source::AiSuggested).unwrap();
        // The AI claims it is finished: recorded as a claim only.
        state::set_subtask_status(conn, sub.id, Status::ClaimedDone).unwrap();
    }

    let mut db = Database::open_existing(&path).unwrap();
    let conn = db.connection_mut();
    let state_now = state::load_state(conn).unwrap();
    assert_eq!(state_now.subtasks[0].status, Status::ClaimedDone);
    let status = ProjectStatus::from_state(&state_now);
    assert_eq!(status.review.unverified_completions, 1);
    assert_eq!(status.review.unconfirmed, 1);

    // It cannot be completed until the user confirms it...
    let err = state::set_subtask_status(conn, 1, Status::Done).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
    assert_eq!(
        state::load_state(conn).unwrap().subtasks[0].status,
        Status::ClaimedDone
    );

    // ...and then only by the user's explicit command.
    state::confirm(conn, ItemKind::Subtask, 1).unwrap();
    assert_eq!(
        state::load_state(conn).unwrap().subtasks[0].status,
        Status::ClaimedDone,
        "confirming does not complete anything"
    );
    state::set_subtask_status(conn, 1, Status::Done).unwrap();
    assert_eq!(state::load_state(conn).unwrap().subtasks[0].status, Status::Done);
}

#[test]
fn a_failed_operation_leaves_a_real_database_unchanged() {
    let dir = initialized();
    let path = db_path(dir.path());
    let mut db = Database::open_existing(&path).unwrap();
    state::create_task(db.connection_mut(), "Only task", "", Source::User).unwrap();
    let before = state::load_state(db.connection()).unwrap();

    assert!(state::set_task_status(db.connection_mut(), 99, Status::Done).is_err());
    assert!(state::set_current_task(db.connection_mut(), 99).is_err());
    assert!(state::add_subtask(db.connection_mut(), "   ", Source::User).is_err());
    assert!(checkpoint::restore(db.connection_mut(), 99).is_err());

    assert_eq!(state::load_state(db.connection()).unwrap(), before);
    assert!(checkpoint::list(db.connection()).unwrap().is_empty());
}

#[test]
fn checkpoint_history_is_protected_at_the_database_level() {
    let dir = initialized();
    let mut db = Database::open_existing(&db_path(dir.path())).unwrap();
    let info = checkpoint::save(db.connection_mut(), "keep").unwrap();
    assert!(db
        .connection()
        .execute("UPDATE checkpoints SET snapshot = '{}'", [])
        .is_err());
    assert!(db.connection().execute("DELETE FROM checkpoints", []).is_err());
    assert_eq!(checkpoint::load(db.connection(), info.id).unwrap().0.message, "keep");
}
