//! One error type for the whole crate. Every message says what happened, whether
//! anything was changed, and what the user can do next.

use std::fmt;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum Error {
    /// A filesystem operation failed.
    Io { context: String, source: io::Error },
    /// A SQLite operation failed.
    Db { context: String, source: rusqlite::Error },
    /// The state database exists but is not a usable SQLite database.
    DbCorrupt(PathBuf),
    /// The database was written by a newer FREELOADER.
    SchemaTooNew { found: i64, supported: i64 },
    /// No `.freeloader/` state was found where it was expected.
    NotInitialized,
    /// A task, subtask, entry or checkpoint id does not exist.
    NotFound(String),
    /// `config.toml` could not be parsed or failed validation.
    Config { path: PathBuf, message: String },
    /// The caller supplied something unusable.
    Invalid(String),
    /// A bug in FREELOADER itself.
    Internal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { context, source } => write!(f, "{}: {}", context, source),
            Error::Db { context, source } => write!(f, "{}: {}", context, source),
            Error::DbCorrupt(path) => write!(
                f,
                "{} is not a valid FREELOADER database.\n  \
                 The file was not modified. If it is damaged, move it somewhere safe \
                 (do not delete it if you need its history), then run `freeloader init` again.",
                path.display()
            ),
            Error::SchemaTooNew { found, supported } => write!(
                f,
                "this project's database uses schema version {}, but this build of FREELOADER \
                 only understands up to version {}.\n  \
                 Nothing was changed. Install a newer FREELOADER to continue.",
                found, supported
            ),
            Error::NotInitialized => write!(
                f,
                "FREELOADER is not initialized here (no .freeloader folder in this directory or its parents).\n  \
                 Run `freeloader init` in your project folder first."
            ),
            Error::Config { path, message } => write!(
                f,
                "invalid configuration in {}: {}\n  \
                 The file was not modified. Fix it and try again, or move it aside and run \
                 `freeloader init` to regenerate the defaults.",
                path.display(),
                message
            ),
            Error::NotFound(message) => write!(f, "{}", message),
            Error::Invalid(message) => write!(f, "{}", message),
            Error::Internal(message) => write!(
                f,
                "internal error: {}\n  This is a bug in FREELOADER; please report it.",
                message
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Db { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Attach a human-readable context to an `io::Result`.
pub(crate) trait IoContext<T> {
    fn io_ctx(self, context: impl Into<String>) -> Result<T>;
}

impl<T> IoContext<T> for std::result::Result<T, io::Error> {
    fn io_ctx(self, context: impl Into<String>) -> Result<T> {
        self.map_err(|source| Error::Io {
            context: context.into(),
            source,
        })
    }
}

/// Attach a human-readable context to a `rusqlite::Result`.
pub(crate) trait DbContext<T> {
    fn db_ctx(self, context: impl Into<String>) -> Result<T>;
}

impl<T> DbContext<T> for std::result::Result<T, rusqlite::Error> {
    fn db_ctx(self, context: impl Into<String>) -> Result<T> {
        self.map_err(|source| Error::Db {
            context: context.into(),
            source,
        })
    }
}
