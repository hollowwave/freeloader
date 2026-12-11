//! `freeloader init`: set up `.freeloader/` in a project, safely and repeatably.
//!
//! Guarantees:
//! * Existing project files are never overwritten (`.gitignore` is only appended to).
//! * Running `init` again is safe: an existing config and database are kept as they are
//!   (a database from an older FREELOADER is migrated forward, which is additive).
//! * Problems are detected *before* anything is written wherever possible.
//! * `.gitignore` is handled first, so local state is never created unprotected.

use std::fs;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::db::Database;
use crate::error::{Error, IoContext, Result};
use crate::gitignore::{self, GitignoreOutcome};
use crate::project::{self, ProjectPaths};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Created,
    Existing,
}

#[derive(Debug, Clone)]
pub struct InitReport {
    pub root: PathBuf,
    pub project_name: String,
    pub ecosystems: Vec<String>,
    pub state_dir: Step,
    pub config: Step,
    pub database: Step,
    pub gitignore: GitignoreOutcome,
    pub schema_version: i64,
}

impl InitReport {
    /// True when every part already existed, i.e. this run created nothing.
    pub fn already_initialized(&self) -> bool {
        self.state_dir == Step::Existing
            && self.config == Step::Existing
            && self.database == Step::Existing
    }
}

/// Initialize FREELOADER in `root` (the project directory).
pub fn init_project(root: &Path) -> Result<InitReport> {
    if !root.is_dir() {
        return Err(Error::Invalid(format!(
            "{} is not a directory.\n  Run `freeloader init` from inside your project folder.",
            root.display()
        )));
    }
    let paths = ProjectPaths::new(root);

    // Validate the state directory before touching anything.
    let state_dir = if paths.state_dir.is_dir() {
        Step::Existing
    } else if paths.state_dir.exists() {
        return Err(Error::Invalid(format!(
            "{} exists but is not a directory.\n  \
             Nothing was changed. Rename or move that file, then run `freeloader init` again.",
            paths.state_dir.display()
        )));
    } else {
        Step::Created
    };

    // Protect the state directory from version control before it exists.
    let gitignore = gitignore::ensure_ignored(&paths.gitignore)?;

    if state_dir == Step::Created {
        fs::create_dir(&paths.state_dir)
            .io_ctx(format!("could not create {}", paths.state_dir.display()))?;
    }

    // Config: keep (and validate) an existing one; otherwise write defaults.
    let (config, config_step) = if paths.config_file.exists() {
        (Config::load(&paths.config_file)?, Step::Existing)
    } else {
        let meta = project::detect(root);
        let config = Config::new(&meta);
        config.write_new(&paths.config_file)?;
        (config, Step::Created)
    };

    // Database: create or open, then migrate.
    let db_step = if paths.db_file.exists() {
        Step::Existing
    } else {
        Step::Created
    };
    let db = Database::create_or_open(&paths.db_file)?;
    db.set_meta_if_absent("created_with_version", env!("CARGO_PKG_VERSION"))?;
    let schema_version = db.schema_version()?;
    drop(db);

    Ok(InitReport {
        root: root.to_path_buf(),
        project_name: config.project.name,
        ecosystems: config.project.detected,
        state_dir,
        config: config_step,
        database: db_step,
        gitignore,
        schema_version,
    })
}
