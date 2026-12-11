//! End-to-end tests that run the real `freeloader` binary, one process per command,
//! so every step proves that state persists between runs.

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::{tempdir, TempDir};

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn fl(dir: &Path, args: &[&str]) -> Out {
    let output = Command::new(env!("CARGO_BIN_EXE_freeloader"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run the freeloader binary");
    Out {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Run a command that must succeed; return its stdout.
fn ok(dir: &Path, args: &[&str]) -> String {
    let out = fl(dir, args);
    assert!(out.ok, "`freeloader {}` failed: {}", args.join(" "), out.stderr);
    out.stdout
}

/// Run a command that must fail; return its stderr.
fn fails(dir: &Path, args: &[&str]) -> String {
    let out = fl(dir, args);
    assert!(
        !out.ok,
        "`freeloader {}` should have failed but printed: {}",
        args.join(" "),
        out.stdout
    );
    out.stderr
}

fn project() -> TempDir {
    let dir = tempdir().unwrap();
    ok(dir.path(), &["init"]);
    dir
}

#[test]
fn commands_fail_clearly_when_not_initialized() {
    let dir = tempdir().unwrap();
    for args in [
        vec!["status"],
        vec!["task", "list"],
        vec!["checkpoint"],
        vec!["decision", "x"],
    ] {
        let err = fails(dir.path(), &args);
        assert!(err.contains("not initialized"), "{:?}: {}", args, err);
        assert!(err.contains("freeloader init"), "{:?}: {}", args, err);
    }
    assert!(
        !dir.path().join(".freeloader").exists(),
        "failing commands must not create state"
    );
}

#[test]
fn full_workflow_persists_across_separate_runs() {
    let dir = project();
    let d = dir.path();

    assert!(ok(d, &["task", "new", "Build login", "-d", "OAuth flow"])
        .contains("Created task #1: Build login (now the current task)"));
    assert!(ok(d, &["subtask", "add", "Schema"]).contains("Added subtask #1 to task #1: Schema"));
    let ai = ok(d, &["subtask", "add", "Routes", "--ai"]);
    assert!(ai.contains("AI suggestion (unconfirmed)"));
    assert!(ai.contains("freeloader confirm subtask 2"));
    assert!(ok(d, &["decision", "Use SQLite"]).contains("Recorded decision #1."));
    assert!(ok(d, &["issue", "Flaky CI", "--ai"]).contains("Recorded issue #2."));
    assert!(ok(d, &["failed", "Global mutex"]).contains("Recorded failed approach #3."));
    assert!(ok(d, &["next", "Write tests"]).contains("Recorded next action #4."));

    // Done rules.
    assert!(ok(d, &["subtask", "set", "1", "done"]).contains("Marked subtask #1 as: done."));
    let refused = fails(d, &["subtask", "set", "2", "done"]);
    assert!(refused.contains("freeloader confirm subtask 2"), "{}", refused);
    let claimed = ok(d, &["subtask", "set", "2", "claimed-done"]);
    assert!(claimed.contains("unverified claim"));

    assert!(ok(d, &["checkpoint", "-m", "end of day"]).contains("Saved checkpoint #1"));

    // A new process sees everything.
    let status = ok(d, &["status"]);
    assert!(status.contains("Current task: #1 Build login  [todo]"), "{}", status);
    assert!(status.contains("OAuth flow"));
    assert!(status.contains("Subtasks (1 of 2 done):"));
    assert!(status.contains("[x] #1 Schema"));
    assert!(status.contains("[?] #2 Routes  - claimed done, NOT verified  [AI suggestion - unconfirmed]"));
    assert!(status.contains("Next action: Write tests"));
    assert!(status.contains("#1 Use SQLite"));
    assert!(status.contains("#2 Flaky CI  [AI suggestion - unconfirmed]"));
    assert!(status.contains("#3 Global mutex"));
    assert!(status.contains("Needs your review:"));
    assert!(status.contains("1 completion claim(s) are NOT verified"));
    assert!(status.contains("Last checkpoint: #1 saved"));
    assert!(status.contains("end of day"));

    // Confirm, then complete by explicit command.
    assert!(ok(d, &["confirm", "subtask", "2"]).contains("Confirmed subtask #2: Routes"));
    assert!(ok(d, &["confirm", "subtask", "2"]).contains("already confirmed"));
    ok(d, &["subtask", "set", "2", "done"]);
    ok(d, &["resolve", "2"]);
    let status = ok(d, &["status"]);
    assert!(status.contains("Subtasks (2 of 2 done):"));
    assert!(!status.contains("Open issues"), "resolved issues leave the report: {}", status);
}

#[test]
fn restore_goes_back_in_time_without_losing_anything() {
    let dir = project();
    let d = dir.path();
    ok(d, &["task", "new", "Build login"]);
    ok(d, &["subtask", "add", "Routes", "--ai"]);
    ok(d, &["subtask", "set", "1", "claimed-done"]);
    ok(d, &["checkpoint", "-m", "claim recorded"]); // #1

    ok(d, &["confirm", "subtask", "1"]);
    ok(d, &["subtask", "set", "1", "done"]);
    ok(d, &["task", "new", "Extra work"]);
    ok(d, &["checkpoint", "-m", "later"]); // #2

    let restored = ok(d, &["checkpoint", "restore", "1"]);
    assert!(restored.contains("Restored checkpoint #1."), "{}", restored);
    assert!(restored.contains("checkpoint #3"), "{}", restored); // automatic backup
    assert!(restored.contains("checkpoint #4"), "{}", restored); // the restore itself

    // Working state is back to the claim.
    let status = ok(d, &["status"]);
    assert!(status.contains("[?] #1 Routes"), "{}", status);
    assert!(!ok(d, &["task", "list"]).contains("Extra work"));

    // History: nothing was lost.
    let list = ok(d, &["checkpoint", "list"]);
    for needle in ["#1 saved", "#2 saved", "#3 saved", "#4 saved", "Automatic backup", "restore of #1"] {
        assert!(list.contains(needle), "missing {:?} in:\n{}", needle, list);
    }
    let backup = ok(d, &["checkpoint", "show", "3"]);
    assert!(backup.contains("Extra work"), "the pre-restore state is inspectable:\n{}", backup);
    assert!(backup.contains("read-only view"));

    // And we can go forward again.
    ok(d, &["checkpoint", "restore", "3"]);
    assert!(ok(d, &["task", "list"]).contains("Extra work"));
}

#[test]
fn checkpoint_with_no_subcommand_saves() {
    let dir = project();
    let out = ok(dir.path(), &["checkpoint"]);
    assert!(out.contains("Saved checkpoint #1"));
    let out = ok(dir.path(), &["checkpoint", "save", "-m", "named"]);
    assert!(out.contains("Saved checkpoint #2"));
}

#[test]
fn malformed_input_and_missing_records_give_clear_errors_and_change_nothing() {
    let dir = project();
    let d = dir.path();
    ok(d, &["task", "new", "Only task"]);

    assert!(fails(d, &["task", "new", ""]).contains("must not be empty"));
    assert!(fails(d, &["task", "new", "two\nlines"]).contains("single line"));
    assert!(fails(d, &["task", "set", "99", "done"]).contains("Task #99 does not exist"));
    assert!(fails(d, &["task", "use", "99"]).contains("Task #99 does not exist"));
    assert!(fails(d, &["subtask", "set", "99", "done"]).contains("Subtask #99 does not exist"));
    assert!(fails(d, &["confirm", "decision", "99"]).contains("Entry #99 does not exist"));
    assert!(fails(d, &["resolve", "99"]).contains("Entry #99 does not exist"));
    assert!(fails(d, &["checkpoint", "restore", "99"]).contains("Checkpoint #99 does not exist"));
    assert!(fails(d, &["checkpoint", "show", "99"]).contains("Checkpoint #99 does not exist"));
    assert!(fails(d, &["checkpoint", "-m", "two\nlines"]).contains("single line"));

    // clap-level rejections
    fails(d, &["task", "set", "1", "finished"]);
    fails(d, &["task", "set", "one", "done"]);
    fails(d, &["confirm", "bogus", "1"]);
    fails(d, &["decision"]);

    // Nothing above changed or added anything.
    let tasks = ok(d, &["task", "list"]);
    assert!(tasks.contains("* #1 Only task  [todo]"));
    assert!(!tasks.contains("#2"));
    assert!(ok(d, &["checkpoint", "list"]).contains("No checkpoints saved yet"));
}

#[test]
fn next_actions_and_subtasks_need_a_current_task() {
    let dir = project();
    let d = dir.path();
    assert!(fails(d, &["subtask", "add", "orphan"]).contains("no current task"));
    assert!(fails(d, &["next", "do it"]).contains("no current task"));
    // Decisions and issues do not need one.
    ok(d, &["decision", "Use Rust"]);
    ok(d, &["issue", "Slow CI"]);
}

#[test]
fn only_issues_can_be_resolved_and_kinds_must_match_when_confirming() {
    let dir = project();
    let d = dir.path();
    ok(d, &["decision", "d", "--ai"]); // entry #1
    ok(d, &["issue", "i", "--ai"]); // entry #2
    assert!(fails(d, &["resolve", "1"]).contains("not an issue"));
    let wrong = fails(d, &["confirm", "decision", "2"]);
    assert!(wrong.contains("freeloader confirm issue 2"), "{}", wrong);
    ok(d, &["confirm", "decision", "1"]);
    ok(d, &["confirm", "issue", "2"]);
}

#[test]
fn marking_a_task_done_warns_about_open_subtasks() {
    let dir = project();
    let d = dir.path();
    ok(d, &["task", "new", "T"]);
    ok(d, &["subtask", "add", "still open"]);
    let out = ok(d, &["task", "set", "1", "done"]);
    assert!(out.contains("warning: 1 subtask(s) of this task are not done yet."), "{}", out);
}

#[test]
fn commands_work_from_a_subdirectory() {
    let dir = project();
    let d = dir.path();
    ok(d, &["task", "new", "From the root"]);
    let sub = d.join("src").join("deep");
    fs::create_dir_all(&sub).unwrap();
    let status = ok(&sub, &["status"]);
    assert!(status.contains("From the root"));
    assert!(status.contains("Project:"));
    ok(&sub, &["decision", "Recorded from a subfolder"]);
    assert!(ok(d, &["status"]).contains("Recorded from a subfolder"));
}

#[test]
fn a_corrupt_database_is_reported_and_left_untouched() {
    let dir = project();
    let d = dir.path();
    let db = d.join(".freeloader").join("state.db");
    let garbage = vec![b'x'; 4096];
    fs::write(&db, &garbage).unwrap();

    let err = fails(d, &["status"]);
    assert!(err.contains("not a valid FREELOADER database"), "{}", err);
    assert_eq!(fs::read(&db).unwrap(), garbage);
}

#[test]
fn a_database_from_a_newer_version_is_refused_and_left_untouched() {
    let dir = project();
    let d = dir.path();
    let db = d.join(".freeloader").join("state.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    let err = fails(d, &["task", "new", "x"]);
    assert!(err.contains("schema version 99"), "{}", err);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(version, 99);
}

#[test]
fn init_still_behaves_as_in_slice_1() {
    let dir = tempdir().unwrap();
    let d = dir.path();
    let first = ok(d, &["init"]);
    assert!(first.contains("Initialized FREELOADER in"));
    let second = ok(d, &["init"]);
    assert!(second.contains("already initialized"));
    assert!(second.contains("Nothing was overwritten."));
    assert!(fs::read_to_string(d.join(".gitignore")).unwrap().contains(".freeloader/"));
}
