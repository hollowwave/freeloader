//! Bounded, read-only project structure discovery (Slice 4B.1).
//!
//! [`discover`] walks a project tree starting at a root directory and reports:
//! * which directories it visited and, for each, which well-known project
//!   manifests it saw directly inside it (so a monorepo with several nested
//!   projects is not flattened into one guess);
//! * every file path it found, deterministically sorted;
//! * the project-wide set of detected ecosystems (the union of every
//!   directory's own detections).
//!
//! This module only ever lists directory entries and inspects their *names* and
//! `symlink_metadata` - it never opens, reads, or follows a symlink to any file.
//! It modifies nothing on disk. Discovery is bounded on three axes (depth,
//! directories visited, files recorded) so it cannot be made to run unbounded
//! time or memory by a pathological or hostile directory tree; hitting a bound
//! is reported via the `*_truncated` flags rather than failing outright.
//!
//! Discovery is deliberately infallible: a missing root, a permission error on
//! some subdirectory, or an unusual filename are all recorded (as
//! [`DiscoveryResult::unreadable`] or simply skipped) rather than turned into an
//! `Err`, because project-structure discovery is a best-effort enrichment, not a
//! required step - the rest of FREELOADER must keep working if it finds nothing
//! useful to say.
//!
//! Generated/dependency/version-control directories (`node_modules`, `target`,
//! `.git`, ...) and anything that looks sensitive (`.ssh`, `.env`, private
//! keys, ...) are excluded via [`crate::exclude`] *before* a directory's
//! contents are ever listed, or a file's path is ever recorded - see
//! [`DiscoveryResult::sensitive_dirs_withheld`] and
//! [`DiscoveryResult::sensitive_files_withheld`] (Slice 4B.2).

use std::collections::BTreeSet;
use std::fs::{self, DirEntry};
use std::path::{Path, PathBuf};

use crate::exclude::{self, Exclusion};
use crate::project::ecosystem_for;

/// Maximum number of directories discovery will descend into and list the
/// contents of (the root counts as the first one). Keeps discovery bounded in
/// very large trees even when nothing below is actually ignored.
pub const MAX_DIRS_VISITED: usize = 2_000;

/// Maximum number of file paths discovery will record. Once reached, no more
/// files are added and [`DiscoveryResult::files_truncated`] is set, but
/// directory traversal (and ecosystem detection) continues so structure
/// information stays complete even when the file list does not.
pub const MAX_FILES_RECORDED: usize = 5_000;

/// Maximum depth below `root` that discovery will descend into. `root` itself
/// is depth 0; its direct children are depth 1.
pub const MAX_DEPTH: usize = 12;

/// One directory discovery visited, with whatever ecosystems it detected
/// directly inside it (by manifest filename only - see [`ecosystem_for`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiscoveredDir {
    /// Path relative to the discovery root. Empty for the root itself.
    pub path: PathBuf,
    /// Ecosystems detected directly inside this directory, sorted and
    /// de-duplicated. Empty if this directory carries no recognized manifest.
    pub ecosystems: Vec<String>,
}

/// The result of one bounded discovery pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryResult {
    /// Every directory visited, including the root, in deterministic
    /// (lexicographic, by relative path) order. A directory excluded by
    /// [`crate::exclude::classify_dir`] (generated or sensitive) is never
    /// visited, so it never appears here.
    pub directories: Vec<DiscoveredDir>,
    /// Every regular file path discovered, relative to the root, in
    /// deterministic (lexicographic) order, capped at [`MAX_FILES_RECORDED`].
    pub files: Vec<PathBuf>,
    /// The project-wide set of detected ecosystems: the union of every
    /// directory's own `ecosystems`, sorted and de-duplicated.
    pub ecosystems: Vec<String>,
    /// True if [`MAX_FILES_RECORDED`] was reached before every file was
    /// recorded - `files` is a prefix, not the complete list.
    pub files_truncated: bool,
    /// True if [`MAX_DIRS_VISITED`] was reached before every directory was
    /// visited - some real subdirectories were not descended into or recorded.
    pub dirs_truncated: bool,
    /// True if [`MAX_DEPTH`] caused at least one directory to be skipped
    /// purely because it was too deep, independent of the two caps above.
    pub depth_truncated: bool,
    /// Paths, relative to the root, that could not be listed (permission
    /// errors and similar) - recorded so a caller can tell "discovery found
    /// nothing here" apart from "discovery could not look here", without ever
    /// exposing *why* a read failed (no raw OS error text is kept).
    pub unreadable: Vec<PathBuf>,
    /// Count of directories withheld because their bare name looked sensitive
    /// (`.ssh`, `.aws`, `.gnupg`, `.kube`, `.freeloader`, ...; see
    /// [`crate::exclude::classify_dir`]). Reported as a count only - never by
    /// name - so a caller can see *that* something was withheld without this
    /// module ever naming it.
    pub sensitive_dirs_withheld: usize,
    /// Count of files withheld because their path looked sensitive (env
    /// files, private keys, credential files, ...; see
    /// [`crate::exclude::classify_file`]). Reported as a count only - never by
    /// name - for the same reason as `sensitive_dirs_withheld`.
    pub sensitive_files_withheld: usize,
}

/// Run bounded, read-only discovery starting at `root`.
///
/// If `root` does not exist, is not a directory, or cannot be listed, this
/// returns an otherwise-empty [`DiscoveryResult`] with `root` itself (as `""`)
/// in `unreadable`, rather than erroring - see the module docs.
pub fn discover(root: &Path) -> DiscoveryResult {
    let mut result = DiscoveryResult::default();
    let mut all_ecosystems: BTreeSet<String> = BTreeSet::new();
    let mut dirs_visited: usize = 0;

    // Explicit work stack instead of recursion: a pathological tree (very deep
    // nesting) must not be able to blow the call stack. Each entry is a
    // directory still to visit, paired with its depth below `root`.
    let mut stack: Vec<(PathBuf, usize)> = vec![(PathBuf::new(), 0)];

    while let Some((rel_dir, depth)) = stack.pop() {
        if dirs_visited >= MAX_DIRS_VISITED {
            result.dirs_truncated = true;
            break;
        }

        let abs_dir = if rel_dir.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel_dir)
        };

        let entries = match fs::read_dir(&abs_dir) {
            Ok(entries) => entries,
            Err(_) => {
                result.unreadable.push(rel_dir.clone());
                continue;
            }
        };

        dirs_visited += 1;

        let mut dir_ecosystems: BTreeSet<String> = BTreeSet::new();
        // Children are gathered first and sorted by name so that both the
        // recorded file/directory order and the order directories are later
        // pushed onto (and popped off) the stack are independent of whatever
        // order the OS happens to hand entries back in.
        let mut child_files: Vec<String> = Vec::new();
        let mut child_dirs: Vec<String> = Vec::new();

        for entry in entries.flatten() {
            let Some(name) = entry_name(&entry) else {
                // Not representable in a way we can safely carry around as a
                // path component; skip rather than guess.
                continue;
            };
            let lower = name.to_lowercase();

            if let Some(label) = ecosystem_for(&lower) {
                dir_ecosystems.insert(label.to_string());
            }

            match entry_kind(&entry) {
                EntryKind::Dir => {
                    // Checked - and, if excluded, counted and dropped -
                    // before this directory's own contents are ever listed:
                    // an excluded directory's children must never be read,
                    // named, or counted individually (Slice 4B.2).
                    match exclude::classify_dir(&name) {
                        Some(Exclusion::Sensitive) => result.sensitive_dirs_withheld += 1,
                        Some(Exclusion::Generated) => {}
                        None => child_dirs.push(name),
                    }
                }
                EntryKind::File => {
                    child_files.push(name);
                }
                // Symlinks (file or dir) and anything else (sockets, devices,
                // unreadable file types) are neither followed nor recorded.
                EntryKind::Other => {}
            }
        }

        child_files.sort();
        child_dirs.sort();

        for name in &child_files {
            let rel_path = rel_dir.join(name);
            // Sensitive filenames are filtered out before they can ever enter
            // `files` - and before the size cap below is even consulted, so a
            // sensitive file never displaces a legitimate one from the
            // recorded (capped) list, nor counts toward `files_truncated`.
            if exclude::classify_file(&rel_path.to_string_lossy()) == Some(Exclusion::Sensitive) {
                result.sensitive_files_withheld += 1;
                continue;
            }
            if result.files.len() >= MAX_FILES_RECORDED {
                result.files_truncated = true;
                break;
            }
            result.files.push(rel_path);
        }

        for label in &dir_ecosystems {
            all_ecosystems.insert(label.clone());
        }
        result.directories.push(DiscoveredDir {
            path: rel_dir.clone(),
            ecosystems: dir_ecosystems.into_iter().collect(),
        });

        if depth >= MAX_DEPTH {
            if !child_dirs.is_empty() {
                result.depth_truncated = true;
            }
            continue;
        }

        // Push in reverse-sorted order so popping the stack (LIFO) still
        // visits children in forward sorted order, keeping `directories`
        // deterministic across runs.
        for name in child_dirs.into_iter().rev() {
            stack.push((rel_dir.join(&name), depth + 1));
        }
    }

    result.directories.sort();
    result.ecosystems = all_ecosystems.into_iter().collect();
    result
}

enum EntryKind {
    Dir,
    File,
    Other,
}

/// The entry's type, found via `symlink_metadata` (never following a symlink)
/// so a symlink to a directory is never mistaken for, or treated as, a real
/// directory to descend into.
fn entry_kind(entry: &DirEntry) -> EntryKind {
    match entry.file_type() {
        Ok(ft) if ft.is_dir() => EntryKind::Dir,
        Ok(ft) if ft.is_file() => EntryKind::File,
        _ => EntryKind::Other,
    }
}

/// The entry's file name as UTF-8, or `None` if it is not valid Unicode. Used
/// only for ecosystem-name matching and for building the relative `PathBuf`s
/// this module reports; an entry with a non-UTF-8 name is simply left out of
/// `files`/`directories` rather than lossily reinterpreted, since discovery
/// output is meant to be used as plain text later on.
fn entry_name(entry: &DirEntry) -> Option<String> {
    entry.file_name().into_string().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn write(root: &Path, rel: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, "x").unwrap();
    }

    fn mkdir(root: &Path, rel: &str) {
        fs::create_dir_all(root.join(rel)).unwrap();
    }

    #[test]
    fn detects_a_rust_project() {
        let dir = tempdir().unwrap();
        write(dir.path(), "Cargo.toml");
        write(dir.path(), "src/main.rs");
        let result = discover(dir.path());
        assert_eq!(result.ecosystems, ["rust"]);
        assert!(result.files.contains(&PathBuf::from("Cargo.toml")));
        assert!(result.files.contains(&PathBuf::from("src/main.rs")));
    }

    #[test]
    fn detects_a_node_project() {
        let dir = tempdir().unwrap();
        write(dir.path(), "package.json");
        assert_eq!(discover(dir.path()).ecosystems, ["node"]);
    }

    #[test]
    fn detects_a_python_project() {
        let dir = tempdir().unwrap();
        write(dir.path(), "pyproject.toml");
        assert_eq!(discover(dir.path()).ecosystems, ["python"]);
    }

    #[test]
    fn detects_a_godot_project() {
        let dir = tempdir().unwrap();
        write(dir.path(), "project.godot");
        assert_eq!(discover(dir.path()).ecosystems, ["godot"]);
    }

    #[test]
    fn multiple_markers_in_the_same_project_are_all_detected() {
        let dir = tempdir().unwrap();
        write(dir.path(), "Cargo.toml");
        write(dir.path(), "package.json");
        assert_eq!(discover(dir.path()).ecosystems, ["node", "rust"]);
    }

    #[test]
    fn an_empty_project_has_no_ecosystems_or_files() {
        let dir = tempdir().unwrap();
        let result = discover(dir.path());
        assert!(result.ecosystems.is_empty());
        assert!(result.files.is_empty());
        assert_eq!(result.directories.len(), 1);
        assert_eq!(result.directories[0].path, PathBuf::new());
    }

    #[test]
    fn a_nonexistent_path_is_reported_as_unreadable_without_panicking() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let result = discover(&missing);
        assert_eq!(result.unreadable, vec![PathBuf::new()]);
        assert!(result.directories.is_empty());
        assert!(result.files.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn an_inaccessible_directory_is_reported_but_does_not_stop_discovery() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        mkdir(dir.path(), "locked");
        write(dir.path(), "locked/secret.txt");
        write(dir.path(), "visible.txt");
        let locked = dir.path().join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        // A privileged user (e.g. root, common in CI/sandboxed containers)
        // ignores Unix permission bits, so the directory may still be
        // readable despite mode 000. In that case this test cannot exercise
        // the permission-denied path at all; skip rather than fail on an
        // environment property unrelated to the code under test.
        let still_readable = fs::read_dir(&locked).is_ok();

        let result = discover(dir.path());

        // Restore permissions so tempdir cleanup can remove the directory.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        if still_readable {
            eprintln!(
                "skipping assertions: running with privileges that bypass directory permissions"
            );
            return;
        }

        assert!(result.unreadable.contains(&PathBuf::from("locked")));
        assert!(result.files.contains(&PathBuf::from("visible.txt")));
    }

    #[test]
    fn nested_project_directories_are_each_detected() {
        let dir = tempdir().unwrap();
        write(dir.path(), "package.json"); // root: a JS monorepo wrapper
        write(dir.path(), "packages/api/Cargo.toml");
        write(dir.path(), "packages/web/package.json");

        let result = discover(dir.path());
        assert_eq!(result.ecosystems, ["node", "rust"]);

        let api_dir = result
            .directories
            .iter()
            .find(|d| d.path == PathBuf::from("packages/api"))
            .expect("packages/api should have been visited");
        assert_eq!(api_dir.ecosystems, ["rust"]);

        let root_dir = result
            .directories
            .iter()
            .find(|d| d.path == PathBuf::new())
            .unwrap();
        assert_eq!(root_dir.ecosystems, ["node"]);
    }

    #[test]
    fn ignored_directories_are_skipped_entirely() {
        let dir = tempdir().unwrap();
        write(dir.path(), "Cargo.toml");
        write(dir.path(), "target/debug/build-marker");
        write(dir.path(), "target/Cargo.toml"); // would falsely look like a nested project
        write(dir.path(), "node_modules/left-pad/package.json");
        mkdir(dir.path(), ".git");
        write(dir.path(), ".git/HEAD");

        let result = discover(dir.path());

        assert!(!result.files.iter().any(|f| f.starts_with("target")));
        assert!(!result.files.iter().any(|f| f.starts_with("node_modules")));
        assert!(!result.files.iter().any(|f| f.starts_with(".git")));
        assert!(!result
            .directories
            .iter()
            .any(|d| d.path.starts_with("target") || d.path.starts_with("node_modules")));
        // The Cargo.toml inside the ignored target/ directory must not count,
        // and package.json inside the ignored node_modules/ must not count -
        // but ".git" existing as a top-level entry still signals "git", the
        // same as top-level `project::detect` has always reported.
        assert_eq!(result.ecosystems, ["git", "rust"]);
    }

    #[test]
    fn large_directory_structures_stay_bounded() {
        let dir = tempdir().unwrap();
        for i in 0..(MAX_FILES_RECORDED + 50) {
            write(dir.path(), &format!("file-{:05}.txt", i));
        }
        let result = discover(dir.path());
        assert_eq!(result.files.len(), MAX_FILES_RECORDED);
        assert!(result.files_truncated);
    }

    #[test]
    fn deeply_nested_directories_are_bounded_by_depth() {
        let dir = tempdir().unwrap();
        let mut rel = PathBuf::new();
        for i in 0..(MAX_DEPTH + 5) {
            rel.push(format!("d{i}"));
        }
        write(dir.path(), rel.join("marker.txt").to_str().unwrap());

        let result = discover(dir.path());
        assert!(result.depth_truncated);
        // Nothing past the depth cap should have been visited.
        assert!(result.directories.iter().all(|d| d.path.components().count() <= MAX_DEPTH));
    }

    #[test]
    fn unusual_filenames_do_not_crash_discovery() {
        let dir = tempdir().unwrap();
        // Names that are legal filenames on every platform FREELOADER
        // supports, including Windows (which, unlike Unix, forbids
        // `< > : " / \ | ? *` and a bare trailing `.` in a filename - those
        // are exercised separately, Unix-only, below, since they would fail
        // to even get created here on Windows and that is a filesystem
        // limitation, not something `discover` needs to tolerate).
        let mut names = vec![
            "with space.txt".to_string(),
            "emoji-🎉.txt".to_string(),
            ".leading-dot".to_string(),
            "-leading-dash.txt".to_string(),
        ];
        #[cfg(unix)]
        names.extend([
            "has'quote.txt".to_string(),
            "has\"doublequote.txt".to_string(),
            "trailing.dot.".to_string(),
        ]);

        let expected = names.len();
        for name in &names {
            write(dir.path(), name);
        }
        let result = discover(dir.path());
        assert_eq!(result.files.len(), expected);
    }

    #[test]
    #[cfg(unix)]
    fn symlinks_are_never_followed() {
        let dir = tempdir().unwrap();
        mkdir(dir.path(), "real");
        write(dir.path(), "real/inside.txt");
        symlink(dir.path().join("real"), dir.path().join("link-to-real")).unwrap();
        write(dir.path(), "target-file.txt");
        symlink(
            dir.path().join("target-file.txt"),
            dir.path().join("link-to-file.txt"),
        )
        .unwrap();

        let result = discover(dir.path());

        assert!(!result
            .directories
            .iter()
            .any(|d| d.path == PathBuf::from("link-to-real")));
        assert!(!result.files.iter().any(|f| f == Path::new("link-to-file.txt")));
        assert!(result.files.contains(&PathBuf::from("real/inside.txt")));
        assert!(result.files.contains(&PathBuf::from("target-file.txt")));
    }

    #[test]
    fn discovery_is_deterministic_across_repeated_runs() {
        let dir = tempdir().unwrap();
        write(dir.path(), "b.txt");
        write(dir.path(), "a.txt");
        mkdir(dir.path(), "zeta");
        mkdir(dir.path(), "alpha");
        write(dir.path(), "zeta/z.txt");
        write(dir.path(), "alpha/a.txt");

        let first = discover(dir.path());
        let second = discover(dir.path());
        assert_eq!(first, second);
    }

    #[test]
    fn discovery_never_modifies_the_project() {
        let dir = tempdir().unwrap();
        write(dir.path(), "Cargo.toml");
        mkdir(dir.path(), "src");
        write(dir.path(), "src/main.rs");

        let before: Vec<_> = {
            let mut v: Vec<_> = walk_paths(dir.path());
            v.sort();
            v
        };
        let _ = discover(dir.path());
        let after: Vec<_> = {
            let mut v: Vec<_> = walk_paths(dir.path());
            v.sort();
            v
        };
        assert_eq!(before, after);
    }

    fn walk_paths(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                out.push(path);
            }
        }
        out
    }
}
