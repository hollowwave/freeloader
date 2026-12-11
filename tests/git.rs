//! Integration tests that exercise FREELOADER's Git inspection against a *real*
//! `git` binary and real repositories, as a companion to the fake-runner parsing
//! and failure-handling tests in `src/git.rs`.
//!
//! Every test here skips gracefully (prints a note and returns) when `git` is not
//! on PATH, so the suite stays green on a machine without Git installed; the
//! fake-runner tests in `src/git.rs` already cover error handling unconditionally.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use tempfile::{tempdir, TempDir};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn git_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

/// Skip a test early, with a visible note, when `git` is unavailable. Returns
/// `true` if the caller should return immediately.
macro_rules! require_git {
    () => {
        if !git_available() {
            eprintln!("skipping: git is not available on PATH");
            return;
        }
    };
}

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn git(dir: &Path, args: &[&str]) -> Out {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    Out {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = git(dir, args);
    assert!(out.ok, "git {} failed: {}", args.join(" "), out.stderr);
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

fn fl_ok(dir: &Path, args: &[&str]) -> String {
    let out = fl(dir, args);
    assert!(out.ok, "`freeloader {}` failed: {}", args.join(" "), out.stderr);
    out.stdout
}

/// A tempdir with `git init` done and `user.name`/`user.email` set, so commits
/// work without depending on any global Git config on the machine running the
/// tests.
fn git_repo() -> TempDir {
    let dir = tempdir().unwrap();
    git_ok(dir.path(), &["init", "-q"]);
    git_ok(dir.path(), &["config", "user.email", "test@example.com"]);
    git_ok(dir.path(), &["config", "user.name", "Test"]);
    dir
}

/// A git repo with FREELOADER also initialized in it, and one commit so the
/// branch is not in the "No commits yet" state. `freeloader init` creates a
/// `.gitignore` (ignoring its own `.freeloader/` state dir); that `.gitignore` is
/// committed too so the resulting repo has a genuinely clean working tree, with
/// `.freeloader/` itself correctly ignored rather than untracked.
fn freeloader_git_project() -> TempDir {
    let dir = git_repo();
    fs::write(dir.path().join("README.md"), "hello\n").unwrap();
    git_ok(dir.path(), &["add", "README.md"]);
    git_ok(dir.path(), &["commit", "-q", "-m", "initial"]);
    fl_ok(dir.path(), &["init"]);
    git_ok(dir.path(), &["add", ".gitignore"]);
    git_ok(dir.path(), &["commit", "-q", "-m", "add .gitignore"]);
    dir
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

#[test]
fn a_clean_repository_is_reported_as_clean() {
    require_git!();
    let dir = freeloader_git_project();

    let status = fl_ok(dir.path(), &["status"]);
    assert!(status.contains("working tree clean"), "status output:\n{status}");
    assert!(!status.contains("not a Git repository"));

    let resume = fl_ok(dir.path(), &["resume"]);
    let sec = section(&resume, "Git state");
    assert!(sec.contains("Working tree is clean."), "resume Git section:\n{sec}");
    // Branch name is whatever the local git chose by default (main or master);
    // just confirm *some* branch line was produced, not a hardcoded name.
    assert!(sec.contains("Branch: "), "resume Git section:\n{sec}");
}

#[test]
fn staged_changes_are_reported() {
    require_git!();
    let dir = freeloader_git_project();
    fs::write(dir.path().join("new.txt"), "content\n").unwrap();
    git_ok(dir.path(), &["add", "new.txt"]);

    let status = fl_ok(dir.path(), &["status"]);
    assert!(status.contains("1 staged"), "status output:\n{status}");

    let resume = fl_ok(dir.path(), &["resume"]);
    let sec = section(&resume, "Git state");
    assert!(sec.contains("Staged changes:"));
    assert!(sec.contains("new.txt"));
}

#[test]
fn unstaged_changes_are_reported() {
    require_git!();
    let dir = freeloader_git_project();
    fs::write(dir.path().join("README.md"), "hello\nmore\n").unwrap();

    let status = fl_ok(dir.path(), &["status"]);
    assert!(status.contains("1 unstaged"), "status output:\n{status}");

    let resume = fl_ok(dir.path(), &["resume"]);
    let sec = section(&resume, "Git state");
    assert!(sec.contains("Unstaged changes:"));
    assert!(sec.contains("README.md"));
    assert!(sec.contains("Unstaged change summary:"));
}

#[test]
fn untracked_files_are_reported() {
    require_git!();
    let dir = freeloader_git_project();
    fs::write(dir.path().join("scratch.txt"), "x\n").unwrap();

    let status = fl_ok(dir.path(), &["status"]);
    assert!(status.contains("1 untracked"), "status output:\n{status}");

    let resume = fl_ok(dir.path(), &["resume"]);
    let sec = section(&resume, "Git state");
    assert!(sec.contains("Untracked files:"));
    assert!(sec.contains("scratch.txt"));
}

#[test]
fn detached_head_is_reported_without_crashing() {
    require_git!();
    let dir = freeloader_git_project();
    let hash = git(dir.path(), &["rev-parse", "HEAD"]).stdout.trim().to_string();
    git_ok(dir.path(), &["checkout", "-q", &hash]);

    let status = fl_ok(dir.path(), &["status"]);
    assert!(status.contains("detached HEAD"), "status output:\n{status}");

    let resume = fl_ok(dir.path(), &["resume"]);
    assert!(section(&resume, "Git state").contains("Branch: detached HEAD"));
}

#[test]
fn a_plain_directory_is_reported_as_not_a_git_repository() {
    require_git!();
    let dir = tempdir().unwrap();
    fl_ok(dir.path(), &["init"]);

    let status = fl_ok(dir.path(), &["status"]);
    assert!(status.contains("Git: not a Git repository."), "status output:\n{status}");

    let resume = fl_ok(dir.path(), &["resume"]);
    assert!(section(&resume, "Git state").contains("not inside a Git repository"));
}

#[test]
fn unusual_filenames_are_handled_correctly() {
    require_git!();
    let dir = freeloader_git_project();

    // A space, and a non-ASCII character - both legal in filenames and both
    // exactly the kind of thing naive whitespace-based status parsing breaks on.
    fs::write(dir.path().join("a file with spaces.txt"), "x\n").unwrap();
    fs::write(dir.path().join("café.txt"), "y\n").unwrap();

    // A staged rename into a name with a space, which is where the real `-z`
    // record format (two NUL-terminated fields, no " -> ") actually matters.
    fs::rename(
        dir.path().join("README.md"),
        dir.path().join("renamed readme.md"),
    )
    .unwrap();
    git_ok(dir.path(), &["add", "-A"]);

    let resume = fl_ok(dir.path(), &["resume"]);
    let sec = section(&resume, "Git state");
    assert!(sec.contains("a file with spaces.txt"), "section:\n{sec}");
    assert!(sec.contains("café.txt"), "section:\n{sec}");
    assert!(
        sec.contains("renamed readme.md (renamed from README.md)"),
        "section:\n{sec}"
    );
}

#[test]
fn an_untracked_env_file_is_withheld_from_the_real_cli_output() {
    // The exact scenario reported: a disposable project with an untracked `.env`
    // alongside an ordinary untracked file.
    require_git!();
    let dir = freeloader_git_project();
    fs::write(dir.path().join(".env"), "SECRET_KEY=abc123\n").unwrap();

    let resume = fl_ok(dir.path(), &["resume"]);
    assert!(!resume.contains(".env"), "resume output must not name .env:\n{resume}");
    assert!(!resume.contains("SECRET_KEY"), "resume output must not contain file contents:\n{resume}");
    let sec = section(&resume, "Git state");
    assert!(sec.contains("1 file(s) withheld"), "section:\n{sec}");

    let status = fl_ok(dir.path(), &["status"]);
    assert!(!status.contains(".env"), "status output must not name .env either:\n{status}");
    assert!(status.contains("1 untracked"), "the true count is still reported:\n{status}");
}

#[test]
fn large_change_sets_stay_bounded_through_the_real_cli() {
    require_git!();
    let dir = freeloader_git_project();
    for i in 0..40 {
        fs::write(dir.path().join(format!("file-{i}.txt")), "x\n").unwrap();
    }

    let resume = fl_ok(dir.path(), &["resume"]);
    assert!(resume.contains("more not shown)"), "resume output:\n{resume}");
}

#[test]
fn resume_output_has_no_absolute_paths_and_no_raw_diff_body() {
    require_git!();
    let dir = freeloader_git_project();

    // A line distinctive enough that it could only appear in resume's output if
    // the raw diff body (not just the `--stat` summary) leaked into the prompt.
    //
    // The changed file is `notes.txt`, not `README.md`: since Slice 4B.4 a README's
    // *current contents* are legitimately captured into the prompt's separate "Observed
    // project files" section, so a marker placed there would be (correct) file content, not
    // a diff leak. `notes.txt` is not a captured file type, so any appearance of the marker
    // can only come from the Git diff. The assertions below are unchanged.
    let marker = "ZZZ_DIFF_BODY_MARKER_SHOULD_NEVER_APPEAR_ZZZ";
    fs::write(dir.path().join("notes.txt"), "hello\n").unwrap();
    git_ok(dir.path(), &["add", "notes.txt"]);
    git_ok(dir.path(), &["commit", "-q", "-m", "add notes"]);
    fs::write(dir.path().join("notes.txt"), format!("hello\n{marker}\n")).unwrap();
    fs::write(dir.path().join("scratch.txt"), "untracked\n").unwrap();
    git_ok(dir.path(), &["add", "notes.txt"]);

    let resume = fl_ok(dir.path(), &["resume"]);
    assert!(
        !resume.contains(&dir.path().to_string_lossy().to_string()),
        "resume output must not leak the absolute project path:\n{resume}"
    );
    assert!(
        !resume.contains(marker),
        "resume output must not contain raw diff content:\n{resume}"
    );
    assert!(
        !resume.contains("+hello") && !resume.contains("@@"),
        "resume output must not contain unified-diff syntax:\n{resume}"
    );
}

#[test]
fn inspection_does_not_modify_the_working_tree_index_or_history() {
    require_git!();
    let dir = freeloader_git_project();

    // A representative mix: staged, unstaged, and untracked, so every code path
    // in `git.rs` runs during the snapshot.
    fs::write(dir.path().join("staged.txt"), "x\n").unwrap();
    git_ok(dir.path(), &["add", "staged.txt"]);
    fs::write(dir.path().join("README.md"), "hello\nchanged\n").unwrap();
    fs::write(dir.path().join("untracked.txt"), "y\n").unwrap();

    let before = fingerprint(dir.path());

    fl_ok(dir.path(), &["status"]);
    fl_ok(dir.path(), &["resume"]);
    // Run it a second time too - inspection must be idempotent, not just a
    // one-shot accident.
    fl_ok(dir.path(), &["status"]);

    let after = fingerprint(dir.path());
    assert_eq!(
        before, after,
        "Git inspection must not modify the working tree, index, or history"
    );
}

// ---------------------------------------------------------------------------
// Fingerprinting (for the no-mutation test)
// ---------------------------------------------------------------------------

/// A fingerprint of everything that matters for "did Git inspection change
/// anything": HEAD, the full status (staged/unstaged/untracked, byte-for-byte),
/// the raw `.git/index` bytes, and a hash of every file in the working tree
/// (FREELOADER's own `.freeloader` state included, since read-only Git
/// inspection must not touch that either).
fn fingerprint(dir: &Path) -> String {
    let head = git(dir, &["rev-parse", "HEAD"]).stdout;
    let status = git(dir, &["status", "--porcelain=v1", "-z", "--branch"]).stdout;
    let index = fs::read(dir.join(".git").join("index")).unwrap_or_default();
    let tree = hash_tree(dir);
    format!(
        "HEAD={}\nSTATUS={}\nINDEX_LEN={}\nTREE={}",
        head,
        status,
        index.len(),
        tree
    )
}

/// A stable listing of every file's relative path, size, and byte content under
/// `dir` (excluding `.git/objects`, `.git/logs`, and lock files, which legitimately
/// churn simply from *reading* a repository - packed-refs caches, reflog HEAD
/// timestamps, and similar - without the working tree, index, or history having
/// actually changed).
fn hash_tree(dir: &Path) -> String {
    let mut entries = Vec::new();
    walk(dir, dir, &mut entries);
    entries.sort();
    entries.join("\n")
}

fn walk(root: &Path, current: &Path, out: &mut Vec<String>) {
    let Ok(read_dir) = fs::read_dir(current) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap().to_string_lossy().to_string();
        if rel.starts_with(".git/objects")
            || rel.starts_with(".git/logs")
            || rel.ends_with(".lock")
        {
            continue;
        }
        if path.is_dir() {
            walk(root, &path, out);
        } else if let Ok(bytes) = fs::read(&path) {
            out.push(format!("{}:{}:{:x}", rel, bytes.len(), simple_hash(&bytes)));
        }
    }
}

/// A small dependency-free content hash (FNV-1a). Good enough to detect any
/// byte-level change; this is a test helper, not a cryptographic use.
fn simple_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Pull the text of one `## Heading` section out of a prompt, up to the next
/// `## ` heading or the end of the text. Mirrors the equivalent helper in
/// `src/resume.rs`'s own test module.
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let marker = format!("## {heading}");
    let start = text.find(&marker).unwrap_or_else(|| panic!("missing section {heading:?} in:\n{text}"));
    let after = &text[start + marker.len()..];
    match after.find("\n## ") {
        Some(end) => &after[..end],
        None => after,
    }
}
