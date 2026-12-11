//! Project layout constants and lightweight metadata detection.
//!
//! Detection only looks at the *names* of top-level entries, and reads at most two
//! well-known manifest files (`Cargo.toml`, `pyproject.toml`) to find a project name.
//! It never reads `.env` files, keys, or anything else.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const STATE_DIR: &str = ".freeloader";
pub const CONFIG_FILE: &str = "config.toml";
pub const DB_FILE: &str = "state.db";

/// Manifests larger than this are ignored for name detection.
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_NAME_CHARS: usize = 120;

#[derive(Debug, Clone)]
pub struct ProjectPaths {
    pub root: PathBuf,
    pub state_dir: PathBuf,
    pub config_file: PathBuf,
    pub db_file: PathBuf,
    pub gitignore: PathBuf,
}

impl ProjectPaths {
    pub fn new(root: &Path) -> ProjectPaths {
        let state_dir = root.join(STATE_DIR);
        ProjectPaths {
            root: root.to_path_buf(),
            config_file: state_dir.join(CONFIG_FILE),
            db_file: state_dir.join(DB_FILE),
            gitignore: root.join(".gitignore"),
            state_dir,
        }
    }
}

/// Find the project that owns `start`: the nearest directory (starting at `start` itself,
/// then its parents) that contains an initialized `.freeloader/state.db`.
/// Only looks for that one well-known path; reads nothing else.
pub fn find_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|dir| dir.join(STATE_DIR).join(DB_FILE).is_file())
        .map(|dir| dir.to_path_buf())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMetadata {
    pub name: String,
    /// Sorted, de-duplicated labels such as "git", "node", "python", "rust".
    pub ecosystems: Vec<String>,
}

/// Detect the project name and ecosystems from the top level of `root`.
pub fn detect(root: &Path) -> ProjectMetadata {
    let mut ecosystems = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if let Some(label) = ecosystem_for(&name) {
                ecosystems.insert(label.to_string());
            }
        }
    }

    let name = manifest_name(root)
        .or_else(|| dir_name(root))
        .unwrap_or_else(|| "project".to_string());

    ProjectMetadata {
        name,
        ecosystems: ecosystems.into_iter().collect(),
    }
}

/// Map a lower-cased directory-entry name to an ecosystem label. Used both for
/// top-level detection ([`detect`]) and for per-directory detection during
/// bounded project discovery (see [`crate::discover`]), so the two stay in sync
/// instead of carrying their own, possibly-diverging marker lists.
pub(crate) fn ecosystem_for(name: &str) -> Option<&'static str> {
    match name {
        "cargo.toml" => Some("rust"),
        "package.json" => Some("node"),
        "pyproject.toml" | "requirements.txt" | "setup.py" | "setup.cfg" => Some("python"),
        "go.mod" => Some("go"),
        "pom.xml" | "build.gradle" | "build.gradle.kts" => Some("java"),
        "gemfile" => Some("ruby"),
        "composer.json" => Some("php"),
        "cmakelists.txt" => Some("cmake"),
        "project.godot" => Some("godot"),
        ".git" => Some("git"),
        _ if name.ends_with(".csproj") || name.ends_with(".fsproj") || name.ends_with(".sln") => {
            Some("dotnet")
        }
        _ => None,
    }
}

fn manifest_name(root: &Path) -> Option<String> {
    if let Some(doc) = read_toml(&root.join("Cargo.toml")) {
        let name = doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str());
        if let Some(clean) = name.and_then(clean_name) {
            return Some(clean);
        }
    }
    if let Some(doc) = read_toml(&root.join("pyproject.toml")) {
        let from_project = doc
            .get("project")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str());
        let from_poetry = doc
            .get("tool")
            .and_then(|t| t.get("poetry"))
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str());
        if let Some(clean) = from_project.or(from_poetry).and_then(clean_name) {
            return Some(clean);
        }
    }
    None
}

fn dir_name(root: &Path) -> Option<String> {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .and_then(|n| clean_name(&n))
}

fn clean_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(MAX_NAME_CHARS).collect())
    }
}

fn read_toml(path: &Path) -> Option<toml::Value> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    toml::from_str::<toml::Value>(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn project_dir(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempdir().unwrap();
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        (dir, root)
    }

    #[test]
    fn paths_are_derived_from_the_root() {
        let paths = ProjectPaths::new(Path::new("proj"));
        assert_eq!(paths.state_dir, Path::new("proj").join(".freeloader"));
        assert_eq!(
            paths.config_file,
            Path::new("proj").join(".freeloader").join("config.toml")
        );
        assert_eq!(
            paths.db_file,
            Path::new("proj").join(".freeloader").join("state.db")
        );
        assert_eq!(paths.gitignore, Path::new("proj").join(".gitignore"));
    }

    #[test]
    fn detects_rust_and_git_and_reads_the_cargo_name() {
        let (_guard, root) = project_dir("folder-name");
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo-app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir(root.join(".git")).unwrap();

        let meta = detect(&root);
        assert_eq!(meta.name, "demo-app");
        assert_eq!(meta.ecosystems, ["git", "rust"]);
    }

    #[test]
    fn reads_the_python_project_name() {
        let (_guard, root) = project_dir("folder-name");
        fs::write(root.join("pyproject.toml"), "[project]\nname = \"pydemo\"\n").unwrap();
        let meta = detect(&root);
        assert_eq!(meta.name, "pydemo");
        assert_eq!(meta.ecosystems, ["python"]);
    }

    #[test]
    fn falls_back_to_the_directory_name() {
        let (_guard, root) = project_dir("my-app");
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::write(root.join("requirements.txt"), "").unwrap();
        let meta = detect(&root);
        assert_eq!(meta.name, "my-app");
        assert_eq!(meta.ecosystems, ["node", "python"]);
    }

    #[test]
    fn detects_godot_projects() {
        let (_guard, root) = project_dir("godot-game");
        fs::write(root.join("project.godot"), "config_version=5\n").unwrap();
        assert_eq!(detect(&root).ecosystems, ["godot"]);
    }

    #[test]
    fn detects_dotnet_case_insensitively() {
        let (_guard, root) = project_dir("dn");
        fs::write(root.join("App.CSPROJ"), "<Project />").unwrap();
        assert_eq!(detect(&root).ecosystems, ["dotnet"]);
    }

    #[test]
    fn empty_directory_has_no_ecosystems() {
        let (_guard, root) = project_dir("empty");
        let meta = detect(&root);
        assert_eq!(meta.name, "empty");
        assert!(meta.ecosystems.is_empty());
    }

    #[test]
    fn malformed_manifest_does_not_break_detection() {
        let (_guard, root) = project_dir("broken");
        fs::write(root.join("Cargo.toml"), "this is [not valid toml").unwrap();
        let meta = detect(&root);
        assert_eq!(meta.name, "broken");
        assert_eq!(meta.ecosystems, ["rust"]);
    }

    #[test]
    fn find_root_walks_up_to_the_initialized_project() {
        let (_guard, root) = project_dir("proj");
        fs::create_dir_all(root.join("src").join("deep")).unwrap();
        assert_eq!(find_root(&root.join("src").join("deep")), None);

        fs::create_dir(root.join(STATE_DIR)).unwrap();
        fs::write(root.join(STATE_DIR).join(DB_FILE), "").unwrap();
        assert_eq!(find_root(&root), Some(root.clone()));
        assert_eq!(find_root(&root.join("src").join("deep")), Some(root.clone()));
    }

    #[test]
    fn find_root_ignores_a_state_dir_without_a_database() {
        let (_guard, root) = project_dir("half");
        fs::create_dir(root.join(STATE_DIR)).unwrap();
        assert_eq!(find_root(&root), None);
    }

    #[test]
    fn secrets_files_do_not_influence_detection() {
        let (_guard, root) = project_dir("secrets");
        fs::write(root.join(".env"), "API_KEY=supersecret").unwrap();
        fs::write(root.join("id_rsa"), "-----BEGIN PRIVATE KEY-----").unwrap();
        let meta = detect(&root);
        assert_eq!(meta.name, "secrets");
        assert!(meta.ecosystems.is_empty());
    }
}
