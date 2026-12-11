//! End-to-end tests for `freeloader resume`: real binary, one process per command,
//! temporary directories only.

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

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = fl(dir, args);
    assert!(out.ok, "`freeloader {}` failed: {}", args.join(" "), out.stderr);
    out.stdout
}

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

/// Everything except the timestamp line, which legitimately differs between runs.
fn without_timestamp(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with("Generated "))
        .collect::<Vec<&str>>()
        .join("\n")
}

/// A realistic project with user items, AI suggestions, a claim and a checkpoint.
fn realistic_project() -> TempDir {
    let dir = project();
    let d = dir.path();
    ok(d, &["task", "new", "Build login", "-d", "OAuth flow"]);
    ok(d, &["subtask", "add", "Schema"]);
    ok(d, &["subtask", "set", "1", "done"]);
    ok(d, &["subtask", "add", "Routes", "--ai"]);
    ok(d, &["subtask", "set", "2", "claimed-done"]);
    ok(d, &["subtask", "add", "Rate limiting", "--ai"]);
    ok(d, &["decision", "Use SQLite"]);
    ok(d, &["decision", "Use Postgres", "--ai"]);
    ok(d, &["issue", "Flaky CI"]);
    ok(d, &["failed", "Global mutex"]);
    ok(d, &["next", "Write tests"]);
    ok(d, &["checkpoint", "-m", "end of day"]);
    dir
}

#[test]
fn resume_prints_only_the_prompt_and_respects_provenance() {
    let dir = realistic_project();
    let d = dir.path();
    let out = fl(d, &["resume"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stderr.is_empty(), "stderr should be empty: {}", out.stderr);
    let text = out.stdout;

    assert!(text.starts_with("# Resume prompt: "), "{}", text);
    assert!(text.contains("No AI wrote this summary."));

    assert!(section(&text, "Current objective").contains("#1 Build login - status: todo"));
    assert!(section(&text, "Current objective").contains("Description: OAuth flow"));

    let progress = section(&text, "Progress on the current objective");
    assert!(progress.contains("Marked done by me:\n- #1 Schema"));
    assert!(progress.contains("Claimed done by an AI - NOT verified:\n- #2 Routes"));
    assert!(!progress.contains("Rate limiting"));

    let decisions = section(&text, "Accepted decisions (treat these as constraints)");
    assert!(decisions.contains("#1 Use SQLite"));
    assert!(!decisions.contains("Use Postgres"), "unconfirmed AI decision must not be accepted");
    let unaccepted = section(&text, "Not yet accepted: AI suggestions (not facts, not decisions)");
    assert!(unaccepted.contains("decision #2: Use Postgres"));
    assert!(unaccepted.contains("subtask #3: Rate limiting"));

    assert!(section(&text, "Known issues (open)").contains("#3 Flaky CI"));
    assert!(section(&text, "Failed approaches (do not repeat)").contains("#4 Global mutex"));
    assert!(section(&text, "Next action").contains("Write tests"));

    let verify = section(&text, "Verification status");
    assert!(verify.contains("0 task(s), 1 subtask(s)"));
    assert!(verify.contains("1 completion claim(s) made by an AI"));
    assert!(verify.contains("test status is UNKNOWN"));

    let checkpoint = section(&text, "Last checkpoint");
    assert!(checkpoint.contains("#1 saved"));
    assert!(checkpoint.contains("\"end of day\""));
    assert!(checkpoint.contains("have not changed since this checkpoint"));

    assert!(
        !text.contains(&d.to_string_lossy().to_string()),
        "the prompt must not contain local paths"
    );
}

#[test]
fn resume_notices_changes_made_after_the_last_checkpoint() {
    let dir = realistic_project();
    let d = dir.path();
    ok(d, &["task", "new", "Write docs"]);
    let text = ok(d, &["resume"]);
    assert!(section(&text, "Last checkpoint").contains("HAVE changed since this checkpoint"));
    // Still only the newest checkpoint is described.
    assert_eq!(text.matches("#1 saved").count(), 1);
}

#[test]
fn confirming_an_ai_decision_moves_it_into_the_accepted_list() {
    let dir = project();
    let d = dir.path();
    ok(d, &["decision", "Use Postgres", "--ai"]);
    let before = ok(d, &["resume"]);
    assert!(!before.contains("## Accepted decisions"));
    assert!(before.contains("decision #1: Use Postgres"));

    ok(d, &["confirm", "decision", "1"]);
    let after = ok(d, &["resume"]);
    assert!(section(&after, "Accepted decisions (treat these as constraints)")
        .contains("#1 Use Postgres [suggested by an AI; I confirmed it]"));
    assert!(!after.contains("## Not yet accepted"));
    assert_eq!(after.matches("Use Postgres").count(), 1);
}

#[test]
fn resume_is_read_only() {
    let dir = realistic_project();
    let d = dir.path();
    let status_before = ok(d, &["status"]);
    let checkpoints_before = ok(d, &["checkpoint", "list"]);
    ok(d, &["resume"]);
    ok(d, &["resume"]);
    assert_eq!(ok(d, &["status"]), status_before);
    assert_eq!(ok(d, &["checkpoint", "list"]), checkpoints_before);
}

#[test]
fn an_empty_project_gets_an_honest_prompt_and_a_note_on_stderr() {
    let dir = project();
    let out = fl(dir.path(), &["resume"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stdout.contains("No current objective is recorded (no tasks exist yet)."));
    assert!(out.stdout.contains("Nothing is recorded for: accepted decisions, known issues, failed approaches."));
    assert!(section(&out.stdout, "Last checkpoint").contains("None saved"));
    assert!(out.stderr.contains("nothing is recorded yet"), "{}", out.stderr);
}

#[test]
fn a_damaged_newest_checkpoint_is_reported_as_unknown_not_as_a_crash() {
    let dir = project();
    let d = dir.path();
    ok(d, &["task", "new", "Still here"]);
    let db = d.join(".freeloader").join("state.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO checkpoints (message, snapshot) VALUES ('broken', 'not json')",
            [],
        )
        .unwrap();
    }
    let out = fl(d, &["resume"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stdout.contains("Still here"));
    let checkpoint = section(&out.stdout, "Last checkpoint");
    assert!(checkpoint.contains("could not be read"), "{}", checkpoint);
    assert!(checkpoint.contains("UNKNOWN"));
}

#[test]
fn after_a_restore_resume_describes_the_restore_checkpoint() {
    let dir = project();
    let d = dir.path();
    ok(d, &["task", "new", "A"]);
    ok(d, &["checkpoint", "-m", "base"]);
    ok(d, &["task", "new", "B"]);
    ok(d, &["checkpoint", "restore", "1"]);
    let text = ok(d, &["resume"]);
    let checkpoint = section(&text, "Last checkpoint");
    assert!(checkpoint.contains("(a restore of #1)"), "{}", checkpoint);
    assert!(checkpoint.contains("have not changed since this checkpoint"));
    assert!(!text.contains("#2 B"), "restored-away work is not in the prompt");
}

#[test]
fn export_writes_the_same_prompt_to_a_new_file() {
    let dir = realistic_project();
    let d = dir.path();
    let printed = ok(d, &["resume"]);

    let confirmation = ok(d, &["resume", "--out", "resume.txt"]);
    assert!(confirmation.contains("Wrote the resume prompt to resume.txt"), "{}", confirmation);
    assert!(
        !confirmation.contains("# Resume prompt"),
        "exporting does not also dump the prompt"
    );

    let written = fs::read_to_string(d.join("resume.txt")).unwrap();
    assert_eq!(without_timestamp(&written), without_timestamp(&printed));
    assert!(written.starts_with("# Resume prompt: "));

    // The short flag works too, and relative paths are relative to the current folder.
    let sub = d.join("notes");
    fs::create_dir(&sub).unwrap();
    ok(&sub, &["resume", "-o", "prompt.txt"]);
    assert!(sub.join("prompt.txt").is_file());
}

#[test]
fn export_never_overwrites_and_explains_how_to_recover() {
    let dir = realistic_project();
    let d = dir.path();

    // A user's own file.
    fs::write(d.join("notes.txt"), "precious notes").unwrap();
    let err = fails(d, &["resume", "--out", "notes.txt"]);
    assert!(err.contains("already exists"), "{}", err);
    assert!(err.contains("not overwritten"), "{}", err);
    assert!(err.contains("different file name"), "{}", err);
    assert_eq!(fs::read_to_string(d.join("notes.txt")).unwrap(), "precious notes");

    // A previous export.
    ok(d, &["resume", "--out", "resume.txt"]);
    let first = fs::read(d.join("resume.txt")).unwrap();
    let err = fails(d, &["resume", "--out", "resume.txt"]);
    assert!(err.contains("not overwritten"), "{}", err);
    assert_eq!(fs::read(d.join("resume.txt")).unwrap(), first);

    // A folder.
    fs::create_dir(d.join("folder")).unwrap();
    assert!(fails(d, &["resume", "--out", "folder"]).contains("already exists"));
}

#[test]
fn export_to_a_missing_folder_fails_cleanly_and_creates_nothing() {
    let dir = realistic_project();
    let d = dir.path();
    let err = fails(d, &["resume", "--out", "nope/resume.txt"]);
    assert!(err.contains("folder does not exist"), "{}", err);
    assert!(!d.join("nope").exists());
}

#[test]
fn resume_fails_clearly_when_not_initialized_and_writes_no_file() {
    let dir = tempdir().unwrap();
    let d = dir.path();
    assert!(fails(d, &["resume"]).contains("not initialized"));
    assert!(fails(d, &["resume", "--out", "resume.txt"]).contains("not initialized"));
    assert!(!d.join("resume.txt").exists());
}

#[test]
fn an_unreadable_database_is_an_error_and_no_file_is_written() {
    let dir = realistic_project();
    let d = dir.path();
    let db = d.join(".freeloader").join("state.db");
    let original = fs::read(&db).unwrap();

    // Corrupt.
    fs::write(&db, vec![b'x'; 4096]).unwrap();
    let err = fails(d, &["resume", "--out", "resume.txt"]);
    assert!(err.contains("not a valid FREELOADER database"), "{}", err);
    assert!(!d.join("resume.txt").exists());
    assert!(fails(d, &["resume"]).contains("not a valid FREELOADER database"));

    // Newer schema.
    fs::write(&db, &original).unwrap();
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    let err = fails(d, &["resume", "--out", "resume.txt"]);
    assert!(err.contains("schema version 99"), "{}", err);
    assert!(!d.join("resume.txt").exists());
}

#[test]
fn resume_works_from_a_subdirectory() {
    let dir = realistic_project();
    let sub = dir.path().join("src").join("deep");
    fs::create_dir_all(&sub).unwrap();
    let text = ok(&sub, &["resume"]);
    assert!(text.contains("#1 Build login"));
}

#[test]
fn resume_does_not_break_the_slice_1_and_2_workflow() {
    let dir = realistic_project();
    let d = dir.path();
    ok(d, &["resume"]);
    // Slice 2 behavior is unchanged afterwards.
    let refused = fails(d, &["subtask", "set", "3", "done"]);
    assert!(refused.contains("freeloader confirm subtask 3"), "{}", refused);
    assert!(ok(d, &["status"]).contains("Current task: #1 Build login"));
    assert!(ok(d, &["checkpoint"]).contains("Saved checkpoint #2"));
    assert!(ok(d, &["init"]).contains("already initialized"));
}
