//! End-to-end tests for `freeloader init`, using only the public library API and
//! temporary directories. Nothing here touches a real project.

use std::fs;
use std::path::Path;

use freeloader::db::{Database, MIGRATIONS};
use freeloader::gitignore::GitignoreOutcome;
use freeloader::init::{init_project, Step};
use freeloader::Error;
use tempfile::tempdir;

fn state(root: &Path, name: &str) -> std::path::PathBuf {
    root.join(".freeloader").join(name)
}

#[test]
fn init_creates_state_in_an_empty_project() {
    let dir = tempdir().unwrap();
    let report = init_project(dir.path()).unwrap();

    assert!(state(dir.path(), "config.toml").is_file());
    assert!(state(dir.path(), "state.db").is_file());
    assert_eq!(report.state_dir, Step::Created);
    assert_eq!(report.config, Step::Created);
    assert_eq!(report.database, Step::Created);
    assert_eq!(report.gitignore, GitignoreOutcome::Created);
    assert_eq!(report.schema_version, MIGRATIONS.len() as i64);
    assert!(!report.already_initialized());

    let gitignore = fs::read_to_string(dir.path().join(".gitignore")).unwrap();
    assert!(gitignore.contains(".freeloader/"));
}

#[test]
fn init_never_overwrites_existing_project_files() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();

    let untouched: [(&str, &str); 4] = [
        ("README.md", "# Hello\n"),
        (
            "Cargo.toml",
            "[package]\nname = \"demo-app\"\nversion = \"0.1.0\"\n",
        ),
        ("src/main.rs", "fn main() {}\n"),
        (".env", "API_KEY=do-not-leak\n"),
    ];
    for (name, content) in untouched.iter().copied() {
        fs::write(root.join(name), content).unwrap();
    }
    let original_gitignore = "target/\n*.log\n";
    fs::write(root.join(".gitignore"), original_gitignore).unwrap();

    let report = init_project(root).unwrap();

    for (name, content) in untouched.iter().copied() {
        assert_eq!(fs::read_to_string(root.join(name)).unwrap(), content, "{}", name);
    }

    assert_eq!(report.gitignore, GitignoreOutcome::Appended);
    let gitignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(gitignore.starts_with(original_gitignore));
    assert!(gitignore.contains(".freeloader/"));

    // Metadata detection used the manifest, and nothing from .env leaked into the config.
    assert_eq!(report.project_name, "demo-app");
    assert_eq!(report.ecosystems, ["rust"]);
    let config = fs::read_to_string(state(root, "config.toml")).unwrap();
    assert!(config.contains("demo-app"));
    assert!(!config.contains("do-not-leak"));
}

#[test]
fn rerunning_init_keeps_config_edits_gitignore_and_database_contents() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_project(root).unwrap();

    let config_path = state(root, "config.toml");
    let custom = "version = 1\n\n[project]\nname = \"custom-name\"\n\n[context]\n\
                  max_file_bytes = 1000\nmax_total_bytes = 5000\nexclude = [\"*.secret\"]\n";
    fs::write(&config_path, custom).unwrap();

    let db_path = state(root, "state.db");
    let db = Database::open_existing(&db_path).unwrap();
    db.connection()
        .execute("INSERT INTO meta (key, value) VALUES ('marker', 'keep-me')", [])
        .unwrap();
    drop(db);
    let gitignore_before = fs::read(root.join(".gitignore")).unwrap();

    let report = init_project(root).unwrap();

    assert!(report.already_initialized());
    assert_eq!(report.project_name, "custom-name");
    assert_eq!(report.gitignore, GitignoreOutcome::AlreadyCovered);
    assert_eq!(fs::read_to_string(&config_path).unwrap(), custom);
    assert_eq!(fs::read(root.join(".gitignore")).unwrap(), gitignore_before);

    let db = Database::open_existing(&db_path).unwrap();
    assert_eq!(db.meta("marker").unwrap(), Some("keep-me".to_string()));
}

#[test]
fn state_survives_reopening_the_project() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init_project(root).unwrap();

    let db = Database::open_existing(&state(root, "state.db")).unwrap();
    assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
    assert!(db.meta("created_at").unwrap().is_some());
    assert_eq!(
        db.meta("created_with_version").unwrap(),
        Some(env!("CARGO_PKG_VERSION").to_string())
    );
}

#[test]
fn init_refuses_a_file_where_the_state_directory_should_be() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join(".freeloader"), "i am a file").unwrap();

    let err = init_project(root).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "got: {err}");
    assert_eq!(fs::read_to_string(root.join(".freeloader")).unwrap(), "i am a file");
    assert!(!root.join(".gitignore").exists(), "nothing else should be created");
}

#[test]
fn init_reports_a_corrupt_database_without_modifying_it() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".freeloader")).unwrap();
    let garbage = vec![b'x'; 4096];
    fs::write(state(root, "state.db"), &garbage).unwrap();

    let err = init_project(root).unwrap_err();
    assert!(matches!(err, Error::DbCorrupt(_)), "got: {err}");
    assert_eq!(fs::read(state(root, "state.db")).unwrap(), garbage);
}

#[test]
fn init_refuses_a_database_from_a_newer_version() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".freeloader")).unwrap();
    let db_path = state(root, "state.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE future (x INTEGER); PRAGMA user_version = 99;")
            .unwrap();
    }

    let err = init_project(root).unwrap_err();
    assert!(matches!(err, Error::SchemaTooNew { found: 99, .. }), "got: {err}");

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 99);
}

#[test]
fn init_reports_an_invalid_config_and_stops_before_creating_a_database() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".freeloader")).unwrap();
    fs::write(state(root, "config.toml"), "this is = = not toml").unwrap();

    let err = init_project(root).unwrap_err();
    assert!(matches!(err, Error::Config { .. }), "got: {err}");
    assert_eq!(
        fs::read_to_string(state(root, "config.toml")).unwrap(),
        "this is = = not toml"
    );
    assert!(!state(root, "state.db").exists());
}

#[test]
fn init_leaves_a_non_utf8_gitignore_untouched_and_still_initializes() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let original: &[u8] = &[0xff, 0xfe, b't', 0x00, b'\n', 0x00];
    fs::write(root.join(".gitignore"), original).unwrap();

    let report = init_project(root).unwrap();
    assert_eq!(report.gitignore, GitignoreOutcome::SkippedNotUtf8);
    assert_eq!(fs::read(root.join(".gitignore")).unwrap(), original);
    assert!(state(root, "state.db").is_file());
}

#[test]
fn init_rejects_a_directory_that_does_not_exist() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("missing");
    let err = init_project(&missing).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "got: {err}");
    assert!(!missing.exists());
}

#[test]
fn init_appends_the_positive_rule_when_gitignore_only_contains_a_negation() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let original = "target/\r\n!.freeloader/\r\n";
    fs::write(root.join(".gitignore"), original).unwrap();

    let report = init_project(root).unwrap();
    assert_eq!(report.gitignore, GitignoreOutcome::Appended);

    let after = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(after.starts_with(original), "existing content must be preserved");
    assert!(after.ends_with(".freeloader/\r\n"), "positive rule must come last; CRLF kept");
    assert!(!after.replace("\r\n", "").contains('\n'), "no stray LF-only line endings");

    // A second run recognises the appended rule and changes nothing.
    let report = init_project(root).unwrap();
    assert_eq!(report.gitignore, GitignoreOutcome::AlreadyCovered);
    assert_eq!(fs::read_to_string(root.join(".gitignore")).unwrap(), after);
}
