//! Centralized exclusion policy for project-context capture (Slice 4B.2).
//!
//! Everything FREELOADER gathers about a project for a resume prompt - file
//! discovery ([`crate::discover`], Slice 4B.1), and bounded file-content
//! capture still to come (4B.3) - is meant to go through this module's two
//! entry points, [`classify_dir`] and [`classify_file`], before a path is ever
//! allowed to enter captured context. Neither reinvents its rules:
//!
//! * secret-like names and directories reuse [`crate::resume`]'s existing
//!   Slice 4A heuristic (`is_sensitive_path` / `is_sensitive_dir_name` - the
//!   same functions that already withhold sensitive paths from Git-change
//!   output), so there is exactly one definition of "looks like a secret" for
//!   the whole crate, not a second one that could drift out of sync;
//! * generated/dependency/build/version-control directory names are defined
//!   once, here ([`GENERATED_DIR_NAMES`]), and [`crate::discover`] calls into
//!   this module rather than keeping its own copy of the same list.
//!
//! Every decision here is made from a path string or a bare directory name
//! alone - this module never opens, reads, or otherwise inspects a file's
//! contents, so a file can be excluded without FREELOADER ever looking at what
//! is inside it. Callers are expected to classify a directory *before*
//! listing its contents (so an excluded directory's children are never seen at
//! all) and to classify a file *before* adding it to any captured output.

use crate::resume::{is_sensitive_dir_name, is_sensitive_path};

/// Why a directory or file was excluded from captured project context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclusion {
    /// Looks like it holds secrets or credentials - see
    /// [`crate::resume::is_sensitive_path`] for the exact Slice 4A heuristic
    /// this reuses (env files, private keys, credential files, and a handful
    /// of directories conventionally used to store secrets, plus FREELOADER's
    /// own `.freeloader` state directory).
    Sensitive,
    /// Not secret - just generated, dependency, build/cache, or
    /// version-control content that is never useful project context (e.g.
    /// `node_modules`, `target`, `.git`).
    Generated,
}

/// Directory names excluded purely because they hold generated, dependency,
/// build/cache, or version-control content - never because they might hold
/// secrets (see [`crate::resume::is_sensitive_dir_name`] for that, separate,
/// list). Matching is case-insensitive and applies to a directory's bare name,
/// not its full path, so e.g. a directory literally named `target` is excluded
/// at any depth in the tree, not only at the root.
const GENERATED_DIR_NAMES: &[&str] = &[
    // Version control
    ".git",
    ".hg",
    ".svn",
    // FREELOADER's own state - excluded here as "not useful source content"
    // in addition to being separately classified Sensitive below, since it
    // can hold the project's own captured history.
    ".freeloader",
    // Rust
    "target",
    // Node / JS / TS
    "node_modules",
    ".next",
    ".nuxt",
    ".turbo",
    ".parcel-cache",
    // Python
    "__pycache__",
    ".venv",
    "venv",
    ".tox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    // Java / Gradle / Maven
    ".gradle",
    // General build/dist/output
    "build",
    "dist",
    "out",
    "bin",
    "obj",
    // Package vendoring
    "vendor",
    // Editor/IDE state
    ".idea",
    ".vs",
    ".vscode",
    // Caches
    ".cache",
    // Godot
    ".godot",
    // Flutter/Dart
    ".dart_tool",
];

fn is_generated_dir_name(name: &str) -> bool {
    GENERATED_DIR_NAMES.iter().any(|generated| generated.eq_ignore_ascii_case(name))
}

/// Classify a bare directory name (no separators - just the name itself, as
/// [`std::fs::DirEntry::file_name`] would give it). A caller should check this
/// *before* listing the directory's contents: an excluded directory's children
/// must never be read, named, or counted individually, only the directory
/// itself withheld as one unit. [`Exclusion::Sensitive`] is checked first, so
/// a name that happens to match both lists (there are none today, but future
/// additions might) is reported as the more serious reason.
pub fn classify_dir(name: &str) -> Option<Exclusion> {
    if is_sensitive_dir_name(name) {
        Some(Exclusion::Sensitive)
    } else if is_generated_dir_name(name) {
        Some(Exclusion::Generated)
    } else {
        None
    }
}

/// Classify a file by its path, relative to a project root (forward- or
/// backward-slash separated, case-insensitive - see
/// [`crate::resume::is_sensitive_path`] for the exact normalization rules).
/// Generated *files* are not classified individually here: an entire generated
/// directory is excluded by [`classify_dir`] before its files are ever listed,
/// so by the time a file reaches this function the only thing left to flag is
/// a sensitive filename.
pub fn classify_file(rel_path: &str) -> Option<Exclusion> {
    if is_sensitive_path(rel_path) {
        Some(Exclusion::Sensitive)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- classify_file: sensitive filenames ---------------------------------

    #[test]
    fn env_files_are_excluded_as_sensitive() {
        assert_eq!(classify_file(".env"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file(".env.local"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file(".env.production"), Some(Exclusion::Sensitive));
    }

    #[test]
    fn npmrc_is_excluded_as_sensitive() {
        assert_eq!(classify_file(".npmrc"), Some(Exclusion::Sensitive));
    }

    #[test]
    fn private_key_extensions_are_excluded_as_sensitive() {
        for path in ["id_rsa", "id_ed25519", "server.pem", "server.key", "client.p12", "bundle.pfx", "keystore.jks"] {
            assert_eq!(classify_file(path), Some(Exclusion::Sensitive), "{path} should be sensitive");
        }
    }

    #[test]
    fn credential_filenames_are_excluded_as_sensitive() {
        assert_eq!(classify_file("credentials.json"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file("secrets.yaml"), Some(Exclusion::Sensitive));
    }

    #[test]
    fn ordinary_files_remain_visible() {
        for path in ["src/main.rs", "README.md", "Cargo.toml", "package.json", "notes.txt"] {
            assert_eq!(classify_file(path), None, "{path} should not be excluded");
        }
    }

    #[test]
    fn case_variations_are_still_excluded() {
        assert_eq!(classify_file(".ENV"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file("ID_RSA"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file("Server.PEM"), Some(Exclusion::Sensitive));
    }

    #[test]
    fn windows_path_separators_are_handled() {
        assert_eq!(classify_file(r".ssh\id_rsa"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file(r"config\secrets.yaml"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file(r"src\main.rs"), None);
    }

    // --- classify_file: sensitive files nested inside otherwise-ordinary dirs -

    #[test]
    fn sensitive_files_inside_an_otherwise_valid_project_directory_are_excluded() {
        assert_eq!(classify_file("backend/config/.env"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file("src/credentials.json"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file("src/main.rs"), None, "a sibling ordinary file in the same directory stays visible");
    }

    #[test]
    fn nested_sensitive_directories_exclude_everything_under_them() {
        assert_eq!(classify_file(".ssh/id_rsa"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file("deep/nested/.aws/credentials"), Some(Exclusion::Sensitive));
        assert_eq!(classify_file(".kube/config"), Some(Exclusion::Sensitive));
        // Even an otherwise-ordinary-looking file is withheld purely by virtue
        // of the directory it is in.
        assert_eq!(classify_file(".gnupg/README.txt"), Some(Exclusion::Sensitive));
    }

    // --- classify_dir --------------------------------------------------------

    #[test]
    fn ssh_aws_kube_gnupg_and_freeloader_directories_are_sensitive() {
        for name in [".ssh", ".aws", ".kube", ".gnupg", ".freeloader"] {
            assert_eq!(classify_dir(name), Some(Exclusion::Sensitive), "{name} should be sensitive");
        }
    }

    #[test]
    fn dependency_and_build_directories_are_generated() {
        for name in ["node_modules", "target", "vendor", ".git", "dist", "build"] {
            assert_eq!(classify_dir(name), Some(Exclusion::Generated), "{name} should be generated");
        }
    }

    #[test]
    fn ordinary_directories_are_not_excluded() {
        for name in ["src", "lib", "tests", "docs", "config"] {
            assert_eq!(classify_dir(name), None, "{name} should not be excluded");
        }
    }

    #[test]
    fn directory_classification_is_case_insensitive() {
        assert_eq!(classify_dir(".SSH"), Some(Exclusion::Sensitive));
        assert_eq!(classify_dir("Node_Modules"), Some(Exclusion::Generated));
    }
}
