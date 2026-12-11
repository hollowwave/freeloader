//! Read-only Git context capture for Slice 4A.
//!
//! This module only ever *reads* Git state. It never stages, commits, checks out,
//! resets, or otherwise touches the working tree or the repository's history; the
//! only subprocess invocations it makes are `git rev-parse --is-inside-work-tree`,
//! `git status --porcelain=v1 -z --branch`, and `git diff [--cached] --stat`.
//!
//! Every call that reaches out to `git` is bounded by [`GIT_TIMEOUT`] so a hung or
//! slow invocation cannot hang `freeloader status` / `freeloader resume` forever.
//!
//! Git state is gathered fresh every time; nothing here is persisted to FREELOADER's
//! database, and checkpoints remain entirely independent of Git commits.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// How long a single `git` invocation may run before FREELOADER gives up on it.
///
/// Local git operations (`status`, `diff --stat`, `rev-parse`) normally finish in
/// milliseconds. A few seconds comfortably covers a slow disk or a large working
/// tree, while still bounding a call that is genuinely stuck (for example one
/// waiting on a credential prompt it will never receive).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Public data model
// ---------------------------------------------------------------------------

/// What FREELOADER could determine about the current branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchState {
    /// On a named branch.
    Named(String),
    /// HEAD is detached. `git status --branch` does not report the commit hash in
    /// this case, and a second `git` call to fetch it was judged not worth the
    /// added process-execution surface for Slice 4A.
    Detached,
    /// The branch could not be determined (a query failed or produced output this
    /// parser does not recognize). The reason is kept for display, never invented.
    Unknown(String),
}

/// One changed file, as reported by `git status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeEntry {
    pub path: String,
    /// Present for renames and copies: the path the file had before.
    pub orig_path: Option<String>,
}

/// A `git diff --stat` summary: per-file lines plus the trailing totals line, never
/// the diff body itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiffStat {
    pub file_lines: Vec<String>,
    pub summary: Option<String>,
}

/// Everything read from a confirmed, accessible Git repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitInfo {
    pub branch: BranchState,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    pub staged: Vec<ChangeEntry>,
    pub unstaged: Vec<ChangeEntry>,
    pub untracked: Vec<String>,
    pub conflicted: Vec<String>,
    pub staged_stat: Option<DiffStat>,
    pub unstaged_stat: Option<DiffStat>,
    /// Problems with individual queries (a `diff --stat` call failed, `git status`
    /// produced something unparseable, a call timed out, ...). The repository was
    /// still identified successfully, so these degrade the relevant field rather
    /// than the whole result.
    pub warnings: Vec<String>,
}

/// The outcome of inspecting Git for a project root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitState {
    /// The `git` binary itself could not be run (not installed, not on PATH, or the
    /// OS refused to spawn it).
    Unavailable(String),
    /// This directory is not inside a Git work tree (or is inside a bare repository
    /// with no work tree to inspect).
    NotARepo,
    /// A repository was found but could not be read: permission errors, a corrupt
    /// `.git`, "detected dubious ownership", and similar. Distinct from `NotARepo`
    /// so a real access problem is never reported as "no repository here".
    RepoError(String),
    /// `git` ran but produced output this parser does not recognize, before the
    /// repository could even be confirmed. Kept separate from `RepoError` because it
    /// reflects a parsing gap here, not a reported Git failure.
    Unexpected(String),
    /// The repository was identified and read successfully.
    Present(GitInfo),
}

// ---------------------------------------------------------------------------
// Execution (bounded, std-only)
// ---------------------------------------------------------------------------

/// The result of attempting to run one `git` command.
enum RunResult {
    Exited {
        code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    SpawnFailed(io::ErrorKind),
    TimedOut,
}

/// Indirection so parsing/classification logic can be unit-tested against canned
/// command output instead of a real `git` binary and a real repository.
trait Runner {
    fn run(&self, root: &Path, args: &[&str]) -> RunResult;
}

struct SystemRunner {
    timeout: Duration,
}

impl Runner for SystemRunner {
    fn run(&self, root: &Path, args: &[&str]) -> RunResult {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(root).args(args);
        run_bounded(cmd, self.timeout)
    }
}

/// Run `cmd` to completion, capturing stdout/stderr, but give up after `timeout`.
///
/// Standard library only: the child's stdout and stderr are drained on background
/// threads so the child can never block on a full pipe while the caller waits, and
/// the calling thread polls [`std::process::Child::try_wait`] until the process
/// exits or the deadline passes. On timeout the child is killed and reaped so no
/// process or thread is leaked; whatever partial output it had produced is
/// discarded, since a command that timed out gave us nothing trustworthy anyway.
fn run_bounded(mut cmd: Command, timeout: Duration) -> RunResult {
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return RunResult::SpawnFailed(e.kind()),
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe.take() {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = out_tx.send(buf);
    });
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stderr_pipe.take() {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = err_tx.send(buf);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    break None;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };

    match status {
        Some(status) => {
            let stdout = out_rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
            let stderr = err_rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
            RunResult::Exited {
                code: status.code(),
                stdout,
                stderr,
            }
        }
        None => {
            let _ = child.kill();
            let _ = child.wait();
            RunResult::TimedOut
        }
    }
}

// ---------------------------------------------------------------------------
// Gathering (read-only orchestration)
// ---------------------------------------------------------------------------

/// Inspect the Git repository (if any) at or above `root`. Never fails: every
/// problem is reported through [`GitState`] instead.
pub fn gather(root: &Path) -> GitState {
    gather_with(&SystemRunner { timeout: GIT_TIMEOUT }, root)
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_string()
}

fn gather_with(runner: &dyn Runner, root: &Path) -> GitState {
    match runner.run(root, &["rev-parse", "--is-inside-work-tree"]) {
        RunResult::SpawnFailed(kind) => {
            let reason = if kind == io::ErrorKind::NotFound {
                "git is not installed or not on PATH".to_string()
            } else {
                format!("could not run git ({:?})", kind)
            };
            return GitState::Unavailable(reason);
        }
        RunResult::TimedOut => {
            return GitState::RepoError(
                "git did not respond in time while checking for a repository".to_string(),
            );
        }
        RunResult::Exited { code, stdout, stderr } => {
            let out = String::from_utf8_lossy(&stdout).trim().to_string();
            match (code, out.as_str()) {
                (Some(0), "true") => { /* confirmed repository with a work tree; proceed */ }
                (Some(0), "false") => return GitState::NotARepo,
                (Some(0), other) => {
                    return GitState::Unexpected(format!(
                        "unexpected output from `git rev-parse --is-inside-work-tree`: {:?}",
                        other
                    ));
                }
                (Some(_), _) => {
                    let err = first_line(&String::from_utf8_lossy(&stderr));
                    if err.to_lowercase().contains("not a git repository") {
                        return GitState::NotARepo;
                    }
                    return GitState::RepoError(if err.is_empty() {
                        "git could not access a repository here".to_string()
                    } else {
                        err
                    });
                }
                (None, _) => {
                    return GitState::Unexpected(
                        "git exited without a status code".to_string(),
                    );
                }
            }
        }
    }

    let mut warnings = Vec::new();

    let (branch, ahead, behind, staged, unstaged, untracked, conflicted) =
        match runner.run(root, &["status", "--porcelain=v1", "-z", "--branch"]) {
            RunResult::SpawnFailed(kind) => {
                warnings.push(format!("could not run `git status` ({:?})", kind));
                empty_status()
            }
            RunResult::TimedOut => {
                warnings.push("`git status` did not respond in time".to_string());
                empty_status()
            }
            RunResult::Exited { code, stdout, stderr } => {
                if code != Some(0) {
                    warnings.push(format!(
                        "`git status` failed: {}",
                        first_line(&String::from_utf8_lossy(&stderr))
                    ));
                    empty_status()
                } else {
                    match parse_status(&stdout) {
                        Ok(parsed) => parsed,
                        Err(reason) => {
                            warnings.push(format!(
                                "could not parse `git status` output: {}",
                                reason
                            ));
                            empty_status()
                        }
                    }
                }
            }
        };

    let staged_stat = run_diff_stat(runner, root, true, &mut warnings);
    let unstaged_stat = run_diff_stat(runner, root, false, &mut warnings);

    GitState::Present(GitInfo {
        branch,
        ahead,
        behind,
        staged,
        unstaged,
        untracked,
        conflicted,
        staged_stat,
        unstaged_stat,
        warnings,
    })
}

type StatusTuple = (
    BranchState,
    Option<u32>,
    Option<u32>,
    Vec<ChangeEntry>,
    Vec<ChangeEntry>,
    Vec<String>,
    Vec<String>,
);

fn empty_status() -> StatusTuple {
    (
        BranchState::Unknown("not determined".to_string()),
        None,
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    )
}

fn run_diff_stat(
    runner: &dyn Runner,
    root: &Path,
    staged: bool,
    warnings: &mut Vec<String>,
) -> Option<DiffStat> {
    let args: &[&str] = if staged {
        &["diff", "--cached", "--stat"]
    } else {
        &["diff", "--stat"]
    };
    let label = if staged { "git diff --cached --stat" } else { "git diff --stat" };
    match runner.run(root, args) {
        RunResult::SpawnFailed(kind) => {
            warnings.push(format!("could not run `{}` ({:?})", label, kind));
            None
        }
        RunResult::TimedOut => {
            warnings.push(format!("`{}` did not respond in time", label));
            None
        }
        RunResult::Exited { code, stdout, stderr } => {
            if code != Some(0) {
                warnings.push(format!(
                    "`{}` failed: {}",
                    label,
                    first_line(&String::from_utf8_lossy(&stderr))
                ));
                None
            } else {
                Some(parse_diff_stat(&stdout))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Parsing (pure)
// ---------------------------------------------------------------------------

/// Parse `git status --porcelain=v1 -z --branch` output.
///
/// With `-z`, records are NUL-terminated rather than newline-terminated and paths
/// are never quoted/escaped, so this never tries to split on whitespace or assume a
/// filename stays on one line. A rename or copy record is two NUL-terminated fields
/// (new path, then original path) instead of the ` -> ` form used without `-z`.
fn parse_status(raw: &[u8]) -> Result<StatusTuple, String> {
    let text = String::from_utf8_lossy(raw);
    let mut tokens = text.split('\0');

    let header = match tokens.next() {
        Some(h) if h.starts_with("## ") => h,
        Some(h) => return Err(format!("missing or malformed branch header: {:?}", h)),
        None => return Err("empty status output".to_string()),
    };
    let (branch, ahead, behind) = parse_branch_header(header);

    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();
    let mut conflicted = Vec::new();

    // `-z` terminates every record with NUL, so splitting on '\0' leaves one
    // trailing empty string at the end; drop it rather than treat it as a record.
    let mut rest: Vec<&str> = tokens.collect();
    if rest.last() == Some(&"") {
        rest.pop();
    }

    let mut iter = rest.into_iter();
    while let Some(record) = iter.next() {
        if record.len() < 3 {
            return Err(format!("malformed status record: {:?}", record));
        }
        let xy = &record[0..2];
        let path = &record[3..];
        let mut chars = xy.chars();
        let x = chars.next().unwrap_or(' ');
        let y = chars.next().unwrap_or(' ');

        if x == '?' && y == '?' {
            untracked.push(path.to_string());
            continue;
        }
        let is_conflict =
            x == 'U' || y == 'U' || (x == 'A' && y == 'A') || (x == 'D' && y == 'D');
        if is_conflict {
            conflicted.push(path.to_string());
            continue;
        }

        // Only the staged side carries rename/copy detection in porcelain v1; when
        // it fires, the next NUL-terminated field is the original path.
        let orig_path = if x == 'R' || x == 'C' {
            iter.next().map(|s| s.to_string())
        } else {
            None
        };

        if x != ' ' && x != '?' {
            staged.push(ChangeEntry {
                path: path.to_string(),
                orig_path: orig_path.clone(),
            });
        }
        if y != ' ' && y != '?' {
            unstaged.push(ChangeEntry {
                path: path.to_string(),
                orig_path,
            });
        }
    }

    Ok((branch, ahead, behind, staged, unstaged, untracked, conflicted))
}

/// Parse the `## ...` header line from `git status --branch`.
fn parse_branch_header(header: &str) -> (BranchState, Option<u32>, Option<u32>) {
    let rest = &header[3..]; // strip "## "

    if rest == "HEAD (no branch)" {
        return (BranchState::Detached, None, None);
    }
    if let Some(name) = rest.strip_prefix("No commits yet on ") {
        let name = name.split("...").next().unwrap_or(name).trim();
        return (
            BranchState::Named(format!("{} (no commits yet)", name)),
            None,
            None,
        );
    }

    let (main, bracket) = match (rest.find(" ["), rest.ends_with(']')) {
        (Some(idx), true) => (&rest[..idx], Some(&rest[idx + 2..rest.len() - 1])),
        _ => (rest, None),
    };
    let branch_name = main.split("...").next().unwrap_or(main).trim();
    if branch_name.is_empty() {
        return (
            BranchState::Unknown(format!("could not parse branch header: {:?}", header)),
            None,
            None,
        );
    }

    let mut ahead = None;
    let mut behind = None;
    if let Some(b) = bracket {
        for part in b.split(", ") {
            let part = part.trim();
            if let Some(n) = part.strip_prefix("ahead ") {
                ahead = n.trim().parse().ok();
            } else if let Some(n) = part.strip_prefix("behind ") {
                behind = n.trim().parse().ok();
            }
            // "gone" (upstream deleted) carries no number; ahead/behind are left
            // as unknown rather than guessed.
        }
    }
    (BranchState::Named(branch_name.to_string()), ahead, behind)
}

/// Parse `git diff --stat` / `git diff --cached --stat` output: per-file summary
/// lines plus a trailing totals line. Never a diff body - `--stat` does not produce
/// one.
fn parse_diff_stat(raw: &[u8]) -> DiffStat {
    let text = String::from_utf8_lossy(raw);
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| l.to_string())
        .filter(|l| !l.trim().is_empty())
        .collect();
    let summary = match lines.last() {
        Some(l) if l.contains("changed") => lines.pop(),
        _ => None,
    };
    DiffStat {
        file_lines: lines,
        summary,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    // --- fake runner for parsing / orchestration tests ----------------------

    enum Canned {
        Ok(i32, &'static str, &'static str),
        Spawn(io::ErrorKind),
        Timeout,
    }

    struct FakeRunner {
        calls: Mutex<VecDeque<Canned>>,
    }

    impl FakeRunner {
        fn new(calls: Vec<Canned>) -> Self {
            FakeRunner {
                calls: Mutex::new(calls.into_iter().collect()),
            }
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, _root: &Path, _args: &[&str]) -> RunResult {
            match self.calls.lock().unwrap().pop_front() {
                Some(Canned::Ok(code, out, err)) => RunResult::Exited {
                    code: Some(code),
                    stdout: out.as_bytes().to_vec(),
                    stderr: err.as_bytes().to_vec(),
                },
                Some(Canned::Spawn(kind)) => RunResult::SpawnFailed(kind),
                Some(Canned::Timeout) => RunResult::TimedOut,
                None => panic!("FakeRunner: no more canned calls"),
            }
        }
    }

    fn present(state: GitState) -> GitInfo {
        match state {
            GitState::Present(info) => info,
            other => panic!("expected Present, got {:?}", other),
        }
    }

    // --- top-level classification --------------------------------------------

    #[test]
    fn git_not_installed_is_unavailable() {
        let r = FakeRunner::new(vec![Canned::Spawn(io::ErrorKind::NotFound)]);
        let state = gather_with(&r, Path::new("/x"));
        assert!(matches!(state, GitState::Unavailable(ref s) if s.contains("not installed")));
    }

    #[test]
    fn a_spawn_error_other_than_not_found_is_still_unavailable() {
        let r = FakeRunner::new(vec![Canned::Spawn(io::ErrorKind::PermissionDenied)]);
        let state = gather_with(&r, Path::new("/x"));
        assert!(matches!(state, GitState::Unavailable(_)));
    }

    #[test]
    fn a_plain_directory_is_not_a_repo() {
        let r = FakeRunner::new(vec![Canned::Ok(0, "false\n", "")]);
        assert_eq!(gather_with(&r, Path::new("/x")), GitState::NotARepo);
    }

    #[test]
    fn git_s_own_not_a_repository_error_is_not_a_repo() {
        let r = FakeRunner::new(vec![Canned::Ok(
            128,
            "",
            "fatal: not a git repository (or any of the parent directories): .git\n",
        )]);
        assert_eq!(gather_with(&r, Path::new("/x")), GitState::NotARepo);
    }

    #[test]
    fn a_real_repository_access_problem_is_not_misreported_as_no_repository() {
        let r = FakeRunner::new(vec![Canned::Ok(
            128,
            "",
            "fatal: detected dubious ownership in repository at '/x'\n",
        )]);
        let state = gather_with(&r, Path::new("/x"));
        match state {
            GitState::RepoError(msg) => assert!(msg.contains("dubious ownership")),
            other => panic!("expected RepoError, got {:?}", other),
        }
    }

    #[test]
    fn a_permission_error_is_a_repo_error_not_not_a_repo() {
        let r = FakeRunner::new(vec![Canned::Ok(128, "", "fatal: permission denied\n")]);
        let state = gather_with(&r, Path::new("/x"));
        assert!(matches!(state, GitState::RepoError(_)));
    }

    #[test]
    fn unexpected_rev_parse_output_is_reported_as_unexpected() {
        let r = FakeRunner::new(vec![Canned::Ok(0, "maybe\n", "")]);
        let state = gather_with(&r, Path::new("/x"));
        assert!(matches!(state, GitState::Unexpected(_)));
    }

    #[test]
    fn a_timeout_on_the_first_call_is_a_repo_error_not_a_silent_not_a_repo() {
        let r = FakeRunner::new(vec![Canned::Timeout]);
        let state = gather_with(&r, Path::new("/x"));
        assert!(matches!(state, GitState::RepoError(_)));
    }

    // --- individual query failures degrade, not the whole result -------------

    #[test]
    fn a_failed_status_call_becomes_a_warning_inside_present() {
        let r = FakeRunner::new(vec![
            Canned::Ok(0, "true\n", ""),
            Canned::Ok(128, "", "fatal: something went wrong\n"),
            Canned::Ok(0, "", ""), // diff --cached --stat
            Canned::Ok(0, "", ""), // diff --stat
        ]);
        let info = present(gather_with(&r, Path::new("/x")));
        assert!(matches!(info.branch, BranchState::Unknown(_)));
        assert!(info.staged.is_empty());
        assert!(info.warnings.iter().any(|w| w.contains("git status")));
    }

    #[test]
    fn a_failed_diff_stat_call_becomes_a_warning_and_a_none_field() {
        let r = FakeRunner::new(vec![
            Canned::Ok(0, "true\n", ""),
            Canned::Ok(0, "## main\0", ""),
            Canned::Timeout, // diff --cached --stat
            Canned::Ok(0, "", ""), // diff --stat
        ]);
        let info = present(gather_with(&r, Path::new("/x")));
        assert!(info.staged_stat.is_none());
        assert!(info.unstaged_stat.is_some());
        assert!(info.warnings.iter().any(|w| w.contains("diff --cached --stat")));
    }

    #[test]
    fn unparseable_status_output_is_a_warning_not_a_crash() {
        let r = FakeRunner::new(vec![
            Canned::Ok(0, "true\n", ""),
            Canned::Ok(0, "not a branch header at all", ""),
            Canned::Ok(0, "", ""),
            Canned::Ok(0, "", ""),
        ]);
        let info = present(gather_with(&r, Path::new("/x")));
        assert!(info.warnings.iter().any(|w| w.contains("could not parse")));
    }

    // --- status parsing --------------------------------------------------------

    #[test]
    fn a_clean_repo_on_main_parses_with_no_changes() {
        let (branch, ahead, behind, staged, unstaged, untracked, conflicted) =
            parse_status(b"## main\0").unwrap();
        assert_eq!(branch, BranchState::Named("main".to_string()));
        assert_eq!(ahead, None);
        assert_eq!(behind, None);
        assert!(staged.is_empty());
        assert!(unstaged.is_empty());
        assert!(untracked.is_empty());
        assert!(conflicted.is_empty());
    }

    #[test]
    fn staged_unstaged_and_untracked_are_classified_correctly() {
        let raw = b"## main\0M  staged.txt\0 M unstaged.txt\0MM both.txt\0?? new.txt\0";
        let (_, _, _, staged, unstaged, untracked, conflicted) = parse_status(raw).unwrap();
        assert_eq!(staged.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["staged.txt", "both.txt"]);
        assert_eq!(unstaged.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["unstaged.txt", "both.txt"]);
        assert_eq!(untracked, vec!["new.txt"]);
        assert!(conflicted.is_empty());
    }

    #[test]
    fn a_rename_record_captures_both_the_new_and_the_original_path() {
        // Real `git status --porcelain=v1 -z --branch` output, confirmed against git 2.43.
        let raw = b"## master\0RM a-renamed.txt\0a.txt\0?? b with space.txt\0?? untracked.txt\0";
        let (_, _, _, staged, unstaged, untracked, _) = parse_status(raw).unwrap();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].path, "a-renamed.txt");
        assert_eq!(staged[0].orig_path.as_deref(), Some("a.txt"));
        assert_eq!(unstaged.len(), 1);
        assert_eq!(unstaged[0].path, "a-renamed.txt");
        assert_eq!(unstaged[0].orig_path.as_deref(), Some("a.txt"));
        assert_eq!(untracked, vec!["b with space.txt", "untracked.txt"]);
    }

    #[test]
    fn a_pure_rename_with_no_further_edits_only_appears_staged() {
        let raw = b"## main\0R  new-name.txt\0old-name.txt\0";
        let (_, _, _, staged, unstaged, _, _) = parse_status(raw).unwrap();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].orig_path.as_deref(), Some("old-name.txt"));
        assert!(unstaged.is_empty());
    }

    #[test]
    fn conflicted_entries_are_reported_separately() {
        let raw = b"## main\0UU f.txt\0AA g.txt\0DD h.txt\0";
        let (_, _, _, staged, unstaged, _, conflicted) = parse_status(raw).unwrap();
        assert_eq!(conflicted, vec!["f.txt", "g.txt", "h.txt"]);
        assert!(staged.is_empty());
        assert!(unstaged.is_empty());
    }

    #[test]
    fn a_filename_that_looks_like_a_status_code_is_not_misparsed() {
        // The path itself starts with characters that resemble a status code; the
        // fixed-width "XY " prefix parsing must not be fooled by that.
        let raw = b"## main\0?? ?? weird.txt\0";
        let (_, _, _, _, _, untracked, _) = parse_status(raw).unwrap();
        assert_eq!(untracked, vec!["?? weird.txt"]);
    }

    #[test]
    fn a_malformed_record_is_an_error_not_a_panic() {
        let raw = b"## main\0X\0";
        assert!(parse_status(raw).is_err());
    }

    #[test]
    fn a_missing_header_is_an_error() {
        assert!(parse_status(b"M  file.txt\0").is_err());
    }

    // --- branch header parsing --------------------------------------------------

    #[test]
    fn detached_head_is_reported_without_inventing_a_hash() {
        let (branch, ahead, behind) = parse_branch_header("## HEAD (no branch)");
        assert_eq!(branch, BranchState::Detached);
        assert_eq!(ahead, None);
        assert_eq!(behind, None);
    }

    #[test]
    fn an_empty_repository_reports_the_branch_name() {
        let (branch, _, _) = parse_branch_header("## No commits yet on master");
        assert_eq!(branch, BranchState::Named("master (no commits yet)".to_string()));
    }

    #[test]
    fn ahead_only_is_parsed() {
        let (branch, ahead, behind) = parse_branch_header("## main...origin/main [ahead 2]");
        assert_eq!(branch, BranchState::Named("main".to_string()));
        assert_eq!(ahead, Some(2));
        assert_eq!(behind, None);
    }

    #[test]
    fn ahead_and_behind_are_both_parsed() {
        let (_, ahead, behind) =
            parse_branch_header("## main...origin/main [ahead 3, behind 1]");
        assert_eq!(ahead, Some(3));
        assert_eq!(behind, Some(1));
    }

    #[test]
    fn a_deleted_upstream_is_gone_with_no_invented_numbers() {
        let (branch, ahead, behind) = parse_branch_header("## master...origin/master [gone]");
        assert_eq!(branch, BranchState::Named("master".to_string()));
        assert_eq!(ahead, None);
        assert_eq!(behind, None);
    }

    #[test]
    fn a_branch_with_no_upstream_has_no_ahead_behind() {
        let (branch, ahead, behind) = parse_branch_header("## master");
        assert_eq!(branch, BranchState::Named("master".to_string()));
        assert_eq!(ahead, None);
        assert_eq!(behind, None);
    }

    // --- diff --stat parsing ----------------------------------------------------

    #[test]
    fn diff_stat_separates_file_lines_from_the_summary() {
        // Real `git diff --stat` output (confirmed against git 2.43): both the
        // per-file line and the totals line carry a leading space.
        let raw = b" a.txt | 2 ++\n 1 file changed, 2 insertions(+)\n";
        let stat = parse_diff_stat(raw);
        assert_eq!(stat.file_lines, vec![" a.txt | 2 ++".to_string()]);
        assert_eq!(stat.summary.as_deref(), Some(" 1 file changed, 2 insertions(+)"));
    }

    #[test]
    fn diff_stat_of_no_changes_is_empty() {
        let stat = parse_diff_stat(b"");
        assert!(stat.file_lines.is_empty());
        assert!(stat.summary.is_none());
    }

    #[test]
    fn diff_stat_never_contains_a_diff_body() {
        // `--stat` output never contains `+`/`-` prefixed content lines or `@@`
        // hunk headers; this test documents that assumption rather than testing
        // the parser against something it would never actually receive.
        let raw = b" a.txt | 2 ++\n 1 file changed, 2 insertions(+)\n";
        let stat = parse_diff_stat(raw);
        let joined = format!("{:?}", stat);
        assert!(!joined.contains("@@"));
    }

    // --- bounded execution -------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn a_hung_command_is_killed_at_the_timeout() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let start = Instant::now();
        let result = run_bounded(cmd, Duration::from_millis(150));
        assert!(start.elapsed() < Duration::from_secs(2), "the caller must not block for the full sleep");
        assert!(matches!(result, RunResult::TimedOut));
    }

    #[cfg(unix)]
    #[test]
    fn a_fast_command_returns_its_real_output_within_the_timeout() {
        let mut cmd = Command::new("printf");
        cmd.arg("hello");
        let result = run_bounded(cmd, Duration::from_secs(5));
        match result {
            RunResult::Exited { code, stdout, .. } => {
                assert_eq!(code, Some(0));
                assert_eq!(stdout, b"hello");
            }
            _ => panic!("expected the command to exit normally"),
        }
    }
}
