//! Safe `.gitignore` merging: only ever appends, never rewrites existing lines.
//!
//! Rules:
//! * A missing file is created.
//! * An existing file is only appended to, preserving its line endings.
//! * If the state directory is already effectively ignored, the file is not touched.
//!   "Effectively" follows Git's rule that the LAST matching line wins, so a `!` line
//!   (which un-ignores) can never establish coverage, and a later `!.freeloader/` cancels
//!   an earlier `.freeloader/`. In those cases the positive rule is appended at the end,
//!   where it takes precedence.
//! * A file that is not valid UTF-8 (for example UTF-16 written by old PowerShell
//!   redirection) is left untouched and reported, rather than risking corruption.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use crate::error::{Error, IoContext, Result};

/// The entry FREELOADER adds. The whole state directory is ignored because the
/// database may contain notes about the project that should not be committed.
pub const PATTERN: &str = ".freeloader/";
const COMMENT: &str = "# FREELOADER local state (added by `freeloader init`)";
const IGNORED_NAME: &str = ".freeloader";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitignoreOutcome {
    /// No `.gitignore` existed; a new one was created.
    Created,
    /// Lines were appended to an existing `.gitignore`.
    Appended,
    /// The state directory was already covered; nothing was changed.
    AlreadyCovered,
    /// The file is not UTF-8 text; it was left untouched.
    SkippedNotUtf8,
}

/// Make sure `.freeloader/` is listed in the `.gitignore` at `path`.
pub fn ensure_ignored(path: &Path) -> Result<GitignoreOutcome> {
    match fs::read(path) {
        Ok(bytes) => {
            let content = match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => return Ok(GitignoreOutcome::SkippedNotUtf8),
            };
            if already_covered(&content) {
                return Ok(GitignoreOutcome::AlreadyCovered);
            }
            let addition = build_addition(&content);
            let mut file = OpenOptions::new()
                .append(true)
                .open(path)
                .io_ctx(format!("could not open {} for appending", path.display()))?;
            file.write_all(addition.as_bytes())
                .io_ctx(format!("could not write to {}", path.display()))?;
            Ok(GitignoreOutcome::Appended)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let text = build_addition("");
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .io_ctx(format!("could not create {}", path.display()))?;
            file.write_all(text.as_bytes())
                .io_ctx(format!("could not write to {}", path.display()))?;
            Ok(GitignoreOutcome::Created)
        }
        Err(source) => Err(Error::Io {
            context: format!("could not read {}", path.display()),
            source,
        }),
    }
}

/// True if the state directory is effectively ignored after reading every line.
///
/// Mirrors the parts of Git's semantics that matter here:
/// * the last matching line wins, and `!` un-ignores;
/// * `#` starts a comment and `!` negates only in column 0 (leading spaces are
///   significant, so `"  .freeloader/"` is a different pattern);
/// * trailing spaces are ignored;
/// * a leading UTF-8 BOM is skipped.
///
/// Anything this function does not recognise counts as "not covered", so the worst
/// outcome of a misjudgement is a redundant (harmless) extra line, never a missing one.
fn already_covered(content: &str) -> bool {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut ignored = false;
    for line in content.lines() {
        if line.starts_with('#') {
            continue;
        }
        let line = line.trim_end_matches(' ');
        if line.is_empty() {
            continue;
        }
        let (negated, pattern) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        if normalize(pattern) == IGNORED_NAME {
            ignored = !negated;
        }
    }
    ignored
}

/// Reduce equivalent spellings (`/.freeloader/`, `.freeloader/**`, ...) to `.freeloader`.
fn normalize(pattern: &str) -> &str {
    let mut p = pattern.strip_prefix('/').unwrap_or(pattern);
    loop {
        if let Some(rest) = p.strip_suffix("/**") {
            p = rest;
        } else if let Some(rest) = p.strip_suffix("/*") {
            p = rest;
        } else if let Some(rest) = p.strip_suffix('/') {
            p = rest;
        } else {
            return p;
        }
    }
}

/// Text to append, using the file's existing line-ending style.
fn build_addition(existing: &str) -> String {
    let eol = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::new();
    if !existing.is_empty() {
        if !existing.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(eol); // blank separator line
    }
    out.push_str(COMMENT);
    out.push_str(eol);
    out.push_str(PATTERN);
    out.push_str(eol);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn block(eol: &str) -> String {
        format!("{}{}{}{}", COMMENT, eol, PATTERN, eol)
    }

    /// Run `ensure_ignored` on a temp `.gitignore` (optionally pre-filled) and return
    /// the outcome plus the resulting bytes.
    fn run_on(initial: Option<&[u8]>) -> (GitignoreOutcome, Vec<u8>) {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".gitignore");
        if let Some(bytes) = initial {
            fs::write(&path, bytes).unwrap();
        }
        let outcome = ensure_ignored(&path).unwrap();
        (outcome, fs::read(&path).unwrap())
    }

    #[test]
    fn creates_a_missing_file() {
        let (outcome, bytes) = run_on(None);
        assert_eq!(outcome, GitignoreOutcome::Created);
        assert_eq!(String::from_utf8(bytes).unwrap(), block("\n"));
    }

    #[test]
    fn appends_without_touching_existing_lines() {
        let original = "target/\n*.log\n";
        let (outcome, bytes) = run_on(Some(original.as_bytes()));
        assert_eq!(outcome, GitignoreOutcome::Appended);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with(original));
        assert_eq!(text, format!("{}\n{}", original, block("\n")));
    }

    #[test]
    fn adds_a_newline_when_the_file_does_not_end_with_one() {
        let (outcome, bytes) = run_on(Some(b"target/"));
        assert_eq!(outcome, GitignoreOutcome::Appended);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("target/\n\n{}", block("\n"))
        );
    }

    #[test]
    fn preserves_crlf_line_endings() {
        let (outcome, bytes) = run_on(Some(b"target/\r\n"));
        assert_eq!(outcome, GitignoreOutcome::Appended);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("target/\r\n\r\n{}", block("\r\n"))
        );
    }

    #[test]
    fn an_empty_existing_file_gets_just_the_block() {
        let (outcome, bytes) = run_on(Some(b""));
        assert_eq!(outcome, GitignoreOutcome::Appended);
        assert_eq!(String::from_utf8(bytes).unwrap(), block("\n"));
    }

    #[test]
    fn equivalent_existing_entries_leave_the_file_untouched() {
        for existing in [
            ".freeloader",
            ".freeloader/",
            "/.freeloader/",
            ".freeloader/*",
            ".freeloader/**",
            ".freeloader/   \n",
            "\u{feff}.freeloader/\n",
            "target/\n.freeloader/\n*.log\n",
        ] {
            let (outcome, bytes) = run_on(Some(existing.as_bytes()));
            assert_eq!(outcome, GitignoreOutcome::AlreadyCovered, "for {:?}", existing);
            assert_eq!(bytes, existing.as_bytes(), "for {:?}", existing);
        }
    }

    #[test]
    fn a_negation_alone_does_not_count_as_coverage() {
        let (outcome, bytes) = run_on(Some(b"!.freeloader/\n"));
        assert_eq!(outcome, GitignoreOutcome::Appended);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("!.freeloader/\n\n{}", block("\n"))
        );
    }

    #[test]
    fn every_spelling_of_a_lone_negation_is_not_coverage() {
        for existing in [
            "!.freeloader",
            "!.freeloader/\n",
            "!/.freeloader/\n",
            "!.freeloader/*\n",
            "!.freeloader/**\n",
            "\u{feff}!.freeloader/\n",
        ] {
            let (outcome, bytes) = run_on(Some(existing.as_bytes()));
            assert_eq!(outcome, GitignoreOutcome::Appended, "for {:?}", existing);
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.starts_with(existing), "for {:?}", existing);
            assert!(text.ends_with(&block("\n")), "for {:?}", existing);
        }
    }

    #[test]
    fn a_lone_negation_keeps_crlf_and_handles_a_missing_final_newline() {
        let (_, bytes) = run_on(Some(b"!.freeloader/\r\n"));
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("!.freeloader/\r\n\r\n{}", block("\r\n"))
        );

        let (_, bytes) = run_on(Some(b"!.freeloader/"));
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("!.freeloader/\n\n{}", block("\n"))
        );
    }

    #[test]
    fn the_last_matching_line_wins() {
        // Ignored, then un-ignored: not covered, so the positive rule is appended last.
        let original = ".freeloader/\n!.freeloader/\n";
        let (outcome, bytes) = run_on(Some(original.as_bytes()));
        assert_eq!(outcome, GitignoreOutcome::Appended);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with(original));
        assert!(text.ends_with(&block("\n")));

        // Un-ignored, then ignored: covered, file untouched.
        for existing in [
            "!.freeloader/\n.freeloader/\n",
            ".freeloader/\n!.freeloader/\n.freeloader/\n",
        ] {
            let (outcome, bytes) = run_on(Some(existing.as_bytes()));
            assert_eq!(outcome, GitignoreOutcome::AlreadyCovered, "for {:?}", existing);
            assert_eq!(bytes, existing.as_bytes(), "for {:?}", existing);
        }
    }

    #[test]
    fn negating_something_else_does_not_cancel_coverage() {
        let existing = ".freeloader/\n!other/\n!docs/.freeloader/\n";
        let (outcome, bytes) = run_on(Some(existing.as_bytes()));
        assert_eq!(outcome, GitignoreOutcome::AlreadyCovered);
        assert_eq!(bytes, existing.as_bytes());
    }

    #[test]
    fn leading_whitespace_makes_a_different_pattern() {
        // In Git, leading spaces are part of the pattern, so this does not ignore .freeloader/.
        let existing = "  .freeloader/\n";
        let (outcome, bytes) = run_on(Some(existing.as_bytes()));
        assert_eq!(outcome, GitignoreOutcome::Appended);
        assert!(String::from_utf8(bytes).unwrap().starts_with(existing));
    }

    #[test]
    fn appending_after_a_negation_is_stable_on_the_next_run() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".gitignore");
        fs::write(&path, "!.freeloader/\n").unwrap();
        assert_eq!(ensure_ignored(&path).unwrap(), GitignoreOutcome::Appended);
        let after_first = fs::read(&path).unwrap();
        assert_eq!(
            ensure_ignored(&path).unwrap(),
            GitignoreOutcome::AlreadyCovered
        );
        assert_eq!(fs::read(&path).unwrap(), after_first);
    }

    #[test]
    fn comments_and_lookalikes_do_not_count_as_coverage() {
        for existing in [
            "# .freeloader/\n",
            "#.freeloader/\n",
            ".freeloader-old/\n",
            "docs/.freeloader/\n",
            "\\!.freeloader/\n",
        ] {
            let (outcome, bytes) = run_on(Some(existing.as_bytes()));
            assert_eq!(outcome, GitignoreOutcome::Appended, "for {:?}", existing);
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.starts_with(existing), "for {:?}", existing);
            assert!(text.ends_with(&block("\n")), "for {:?}", existing);
        }
    }

    #[test]
    fn non_utf8_files_are_left_untouched() {
        let original: &[u8] = &[0xff, 0xfe, b't', 0x00, b'\n', 0x00];
        let (outcome, bytes) = run_on(Some(original));
        assert_eq!(outcome, GitignoreOutcome::SkippedNotUtf8);
        assert_eq!(bytes, original);
    }

    #[test]
    fn running_twice_is_idempotent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".gitignore");
        fs::write(&path, "target/\n").unwrap();
        assert_eq!(ensure_ignored(&path).unwrap(), GitignoreOutcome::Appended);
        let after_first = fs::read(&path).unwrap();
        assert_eq!(
            ensure_ignored(&path).unwrap(),
            GitignoreOutcome::AlreadyCovered
        );
        assert_eq!(fs::read(&path).unwrap(), after_first);
    }

    #[test]
    fn a_directory_named_gitignore_is_a_clear_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(".gitignore");
        fs::create_dir(&path).unwrap();
        let err = ensure_ignored(&path).unwrap_err();
        assert!(matches!(err, Error::Io { .. }));
    }
}
