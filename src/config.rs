//! `.freeloader/config.toml`: sensible defaults, strict validation, never overwritten.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::project::ProjectMetadata;

pub const CONFIG_VERSION: u32 = 1;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 64 * 1024;
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 256 * 1024;
/// Upper bound that keeps context exports safe on low-memory machines.
pub const MAX_ALLOWED_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

const CONFIG_HEADER: &str = "\
# FREELOADER configuration. Safe to edit by hand.
#
# NOTE: the [context] settings are not applied yet. Do not rely on `exclude`.
# Built-in exclusions always apply to captured project files
# (.env files, private keys, credentials, build output, dependency folders).

";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_version")]
    pub version: u32,
    pub project: ProjectConfig,
    #[serde(default)]
    pub context: ContextConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub name: String,
    #[serde(default)]
    pub detected: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextConfig {
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: u64,
    #[serde(default = "default_max_total_bytes")]
    pub max_total_bytes: u64,
    #[serde(default)]
    pub exclude: Vec<String>,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

fn default_max_file_bytes() -> u64 {
    DEFAULT_MAX_FILE_BYTES
}

fn default_max_total_bytes() -> u64 {
    DEFAULT_MAX_TOTAL_BYTES
}

impl Default for ContextConfig {
    fn default() -> Self {
        ContextConfig {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            exclude: Vec::new(),
        }
    }
}

impl Config {
    /// Build the default configuration for a freshly detected project.
    pub fn new(meta: &ProjectMetadata) -> Config {
        Config {
            version: CONFIG_VERSION,
            project: ProjectConfig {
                name: meta.name.clone(),
                detected: meta.ecosystems.clone(),
            },
            context: ContextConfig::default(),
        }
    }

    /// Check values that serde cannot check. Returns a plain message on failure.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.version > CONFIG_VERSION {
            return Err(format!(
                "config version {} is newer than this build supports ({}); install a newer FREELOADER",
                self.version, CONFIG_VERSION
            ));
        }
        if self.project.name.trim().is_empty() {
            return Err("project.name must not be empty".to_string());
        }
        if self.context.max_file_bytes == 0 {
            return Err("context.max_file_bytes must be greater than 0".to_string());
        }
        if self.context.max_total_bytes < self.context.max_file_bytes {
            return Err(
                "context.max_total_bytes must be at least context.max_file_bytes".to_string(),
            );
        }
        if self.context.max_total_bytes > MAX_ALLOWED_TOTAL_BYTES {
            return Err(format!(
                "context.max_total_bytes must be at most {} (64 MiB)",
                MAX_ALLOWED_TOTAL_BYTES
            ));
        }
        if self.context.exclude.iter().any(|p| p.trim().is_empty()) {
            return Err("context.exclude must not contain empty patterns".to_string());
        }
        Ok(())
    }

    /// Render as a commented TOML document.
    pub fn to_toml_string(&self) -> Result<String> {
        let body = toml::to_string_pretty(self).map_err(|e| {
            Error::Internal(format!("could not serialize the configuration: {}", e))
        })?;
        Ok(format!("{}{}", CONFIG_HEADER, body))
    }

    /// Load and validate an existing config file. Never modifies it.
    pub fn load(path: &Path) -> Result<Config> {
        let text = fs::read_to_string(path).map_err(|source| Error::Io {
            context: format!("could not read {}", path.display()),
            source,
        })?;
        let config: Config = toml::from_str(&text).map_err(|e| Error::Config {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        config.validate().map_err(|message| Error::Config {
            path: path.to_path_buf(),
            message,
        })?;
        Ok(config)
    }

    /// Create the config file. Fails if the file already exists; never overwrites.
    pub fn write_new(&self, path: &Path) -> Result<()> {
        let text = self.to_toml_string()?;
        write_new_file(path, text.as_bytes()).map_err(|source| Error::Io {
            context: format!("could not create {}", path.display()),
            source,
        })
    }
}

/// Create `path` exclusively and write `bytes`. If the write fails after the file was
/// created, the partial file is removed so a later run does not trip over it.
pub(crate) fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample() -> Config {
        Config::new(&ProjectMetadata {
            name: "demo".to_string(),
            ecosystems: vec!["rust".to_string()],
        })
    }

    #[test]
    fn default_config_is_valid() {
        assert!(sample().validate().is_ok());
    }

    #[test]
    fn rendered_config_round_trips_and_has_a_header() {
        let config = sample();
        let text = config.to_toml_string().unwrap();
        assert!(text.starts_with("# FREELOADER configuration"));
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, config);
    }

    #[test]
    fn awkward_project_names_round_trip() {
        let mut config = sample();
        config.project.name = "we\"ird \\ name\twith\nnewline and é".to_string();
        let parsed: Config = toml::from_str(&config.to_toml_string().unwrap()).unwrap();
        assert_eq!(parsed, config);
    }

    #[test]
    fn missing_optional_sections_use_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[project]\nname = \"x\"\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.version, CONFIG_VERSION);
        assert!(config.project.detected.is_empty());
        assert_eq!(config.context, ContextConfig::default());
    }

    #[test]
    fn invalid_toml_is_a_config_error_naming_the_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "name = = 1").unwrap();
        let err = Config::load(&path).unwrap_err();
        assert!(matches!(err, Error::Config { .. }));
        assert!(err.to_string().contains("config.toml"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "name = = 1");
    }

    #[test]
    fn config_from_a_newer_version_is_rejected() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "version = 99\n[project]\nname = \"x\"\n").unwrap();
        assert!(matches!(
            Config::load(&path).unwrap_err(),
            Error::Config { .. }
        ));
    }

    #[test]
    fn validation_rejects_bad_values() {
        let mut c = sample();
        c.project.name = "   ".to_string();
        assert!(c.validate().is_err());

        let mut c = sample();
        c.context.max_file_bytes = 0;
        assert!(c.validate().is_err());

        let mut c = sample();
        c.context.max_file_bytes = 1000;
        c.context.max_total_bytes = 999;
        assert!(c.validate().is_err());

        let mut c = sample();
        c.context.max_total_bytes = MAX_ALLOWED_TOTAL_BYTES + 1;
        assert!(c.validate().is_err());

        let mut c = sample();
        c.context.exclude = vec!["ok".to_string(), "  ".to_string()];
        assert!(c.validate().is_err());
    }

    #[test]
    fn write_new_creates_the_file_and_load_reads_it_back() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = sample();
        config.write_new(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), config);
    }

    #[test]
    fn write_new_never_overwrites_an_existing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "keep me").unwrap();
        let err = sample().write_new(&path).unwrap_err();
        assert!(matches!(err, Error::Io { .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep me");
    }
}
