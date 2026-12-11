//! SQLite persistence: opening the project database and applying migrations.
//!
//! Rules this module enforces:
//! * Migrations are forward-only, numbered 1, 2, 3, ... and each one runs in its own
//!   transaction together with the `user_version` bump, so a failure leaves the
//!   database exactly as it was.
//! * A database written by a newer FREELOADER is refused, never downgraded.
//! * A file that is not a SQLite database is reported, never overwritten.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};

use crate::error::{DbContext, Error, Result};

/// One forward-only schema change. Versions must be 1, 2, 3, ... with no gaps.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub sql: &'static str,
}

/// All schema changes, in order. Never edit a migration once it has shipped;
/// add a new one instead.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: include_str!("../migrations/001_baseline.sql"),
    },
    Migration {
        version: 2,
        sql: include_str!("../migrations/002_tasks_and_checkpoints.sql"),
    },
];

#[derive(Debug)]
pub struct Database {
    conn: Connection,
    path: PathBuf,
}

impl Database {
    /// Open the database at `path`, creating it if needed, then apply pending migrations.
    pub fn create_or_open(path: &Path) -> Result<Database> {
        let conn = Connection::open(path)
            .db_ctx(format!("could not open the database {}", path.display()))
            .map_err(|e| classify(path, e))?;
        Self::finish(conn, path)
    }

    /// Open an existing database only. Never creates a file.
    pub fn open_existing(path: &Path) -> Result<Database> {
        if !path.is_file() {
            return Err(Error::NotInitialized);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .db_ctx(format!("could not open the database {}", path.display()))
        .map_err(|e| classify(path, e))?;
        Self::finish(conn, path)
    }

    fn finish(mut conn: Connection, path: &Path) -> Result<Database> {
        configure_and_migrate(&mut conn).map_err(|e| classify(path, e))?;
        Ok(Database {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn schema_version(&self) -> Result<i64> {
        read_user_version(&self.conn)
    }

    /// Read a value from the `meta` table.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |row| {
                row.get(0)
            })
            .optional()
            .db_ctx("could not read project metadata")
    }

    /// Store a `meta` value only if the key is not already present.
    pub fn set_meta_if_absent(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)",
                params![key, value],
            )
            .db_ctx("could not write project metadata")?;
        Ok(())
    }
}

fn configure_and_migrate(conn: &mut Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(5))
        .db_ctx("could not configure the database connection")?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .db_ctx("could not configure the database connection")?;
    migrate(conn, MIGRATIONS)
}

fn read_user_version(conn: &Connection) -> Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .db_ctx("could not read the database schema version")
}

/// Apply every migration newer than the database's current `user_version`.
pub fn migrate(conn: &mut Connection, migrations: &[Migration]) -> Result<()> {
    for (index, m) in migrations.iter().enumerate() {
        if m.version != index as i64 + 1 {
            return Err(Error::Internal(format!(
                "migration list is not contiguous: expected version {} but found {}",
                index + 1,
                m.version
            )));
        }
    }

    let current = read_user_version(conn)?;
    let latest = migrations.len() as i64;
    if current > latest {
        return Err(Error::SchemaTooNew {
            found: current,
            supported: latest,
        });
    }

    for m in migrations.iter().filter(|m| m.version > current) {
        let tx = conn
            .transaction()
            .db_ctx("could not start a migration transaction")?;
        tx.execute_batch(m.sql).db_ctx(format!(
            "migration {} failed (the database was left unchanged)",
            m.version
        ))?;
        tx.pragma_update(None, "user_version", m.version)
            .db_ctx("could not record the new schema version")?;
        tx.commit().db_ctx(format!(
            "could not commit migration {} (the database was left unchanged)",
            m.version
        ))?;
    }
    Ok(())
}

/// Turn "this is not a SQLite file" failures into a clear, dedicated error.
fn classify(path: &Path, err: Error) -> Error {
    let corrupt = match &err {
        Error::Db {
            source: rusqlite::Error::SqliteFailure(code, _),
            ..
        } => matches!(
            code.code,
            ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt
        ),
        _ => false,
    };
    if corrupt {
        Error::DbCorrupt(path.to_path_buf())
    } else {
        err
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn table_exists(conn: &Connection, name: &str) -> bool {
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![name],
                |row| row.get(0),
            )
            .unwrap();
        count == 1
    }

    #[test]
    fn creates_database_at_latest_schema_version() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = Database::create_or_open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
        assert!(table_exists(db.connection(), "meta"));
        assert!(db.meta("created_at").unwrap().is_some());
    }

    #[test]
    fn migration_2_creates_the_task_and_checkpoint_tables() {
        let dir = tempdir().unwrap();
        let db = Database::create_or_open(&dir.path().join("state.db")).unwrap();
        for table in ["meta", "tasks", "subtasks", "entries", "checkpoints"] {
            assert!(table_exists(db.connection(), table), "missing table {}", table);
        }
    }

    #[test]
    fn data_survives_close_and_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = Database::create_or_open(&path).unwrap();
        db.connection()
            .execute("INSERT INTO meta (key, value) VALUES ('k', 'v')", [])
            .unwrap();
        drop(db);

        let db = Database::open_existing(&path).unwrap();
        assert_eq!(db.meta("k").unwrap(), Some("v".to_string()));
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
    }

    #[test]
    fn reopening_does_not_rerun_migrations_or_change_created_at() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.db");
        let first = Database::create_or_open(&path).unwrap();
        let created = first.meta("created_at").unwrap();
        drop(first);
        let second = Database::create_or_open(&path).unwrap();
        assert_eq!(second.meta("created_at").unwrap(), created);
    }

    #[test]
    fn set_meta_if_absent_never_overwrites() {
        let dir = tempdir().unwrap();
        let db = Database::create_or_open(&dir.path().join("state.db")).unwrap();
        db.set_meta_if_absent("who", "first").unwrap();
        db.set_meta_if_absent("who", "second").unwrap();
        assert_eq!(db.meta("who").unwrap(), Some("first".to_string()));
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let dir = tempdir().unwrap();
        let db = Database::create_or_open(&dir.path().join("state.db")).unwrap();
        let on: i64 = db
            .connection()
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(on, 1);
    }

    #[test]
    fn open_existing_does_not_create_a_missing_database() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.db");
        let err = Database::open_existing(&path).unwrap_err();
        assert!(matches!(err, Error::NotInitialized));
        assert!(!path.exists());
    }

    #[test]
    fn migrations_apply_in_order_and_record_the_version() {
        let migrations = [
            Migration {
                version: 1,
                sql: "CREATE TABLE a (x INTEGER);",
            },
            Migration {
                version: 2,
                sql: "CREATE TABLE b (x INTEGER);",
            },
        ];
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &migrations).unwrap();
        assert_eq!(read_user_version(&conn).unwrap(), 2);
        assert!(table_exists(&conn, "a"));
        assert!(table_exists(&conn, "b"));

        // Running again is a no-op.
        migrate(&mut conn, &migrations).unwrap();
        assert_eq!(read_user_version(&conn).unwrap(), 2);
    }

    #[test]
    fn only_pending_migrations_run_on_an_older_database() {
        let v1 = [Migration {
            version: 1,
            sql: "CREATE TABLE a (x INTEGER);",
        }];
        let v2 = [
            v1[0],
            Migration {
                version: 2,
                sql: "CREATE TABLE b (x INTEGER);",
            },
        ];
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &v1).unwrap();
        conn.execute("INSERT INTO a (x) VALUES (42)", []).unwrap();
        migrate(&mut conn, &v2).unwrap();
        assert_eq!(read_user_version(&conn).unwrap(), 2);
        let kept: i64 = conn
            .query_row("SELECT x FROM a", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, 42);
    }

    #[test]
    fn a_failing_migration_rolls_back_completely() {
        let migrations = [
            Migration {
                version: 1,
                sql: "CREATE TABLE a (x INTEGER);",
            },
            Migration {
                version: 2,
                sql: "CREATE TABLE b (x INTEGER); THIS IS NOT VALID SQL;",
            },
        ];
        let mut conn = Connection::open_in_memory().unwrap();
        let err = migrate(&mut conn, &migrations).unwrap_err();
        assert!(matches!(err, Error::Db { .. }));
        assert_eq!(read_user_version(&conn).unwrap(), 1);
        assert!(table_exists(&conn, "a"));
        assert!(!table_exists(&conn, "b"));
    }

    #[test]
    fn a_newer_schema_is_refused_and_left_untouched() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        let err = migrate(&mut conn, MIGRATIONS).unwrap_err();
        assert!(matches!(err, Error::SchemaTooNew { found: 99, .. }));
        assert_eq!(read_user_version(&conn).unwrap(), 99);
        assert!(!table_exists(&conn, "meta"));
    }

    #[test]
    fn non_contiguous_migration_lists_are_rejected() {
        let migrations = [Migration {
            version: 2,
            sql: "CREATE TABLE a (x INTEGER);",
        }];
        let mut conn = Connection::open_in_memory().unwrap();
        let err = migrate(&mut conn, &migrations).unwrap_err();
        assert!(matches!(err, Error::Internal(_)));
        assert!(!table_exists(&conn, "a"));
    }

    #[test]
    fn a_file_that_is_not_a_database_is_reported_and_not_modified() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.db");
        let garbage = vec![b'x'; 4096];
        fs::write(&path, &garbage).unwrap();

        let err = Database::create_or_open(&path).unwrap_err();
        assert!(matches!(err, Error::DbCorrupt(_)), "got: {err}");
        assert_eq!(fs::read(&path).unwrap(), garbage);
    }
}
