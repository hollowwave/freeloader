//! End-to-end tests for Slice 4B.4: `freeloader resume` with bounded, observed
//! project context. Real binary, one process per command, temporary directories
//! only. Tests that need Git skip with a visible note when `git` is not on PATH
//! (the Git-free tests cover the same behaviour unconditionally).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::SystemTime;

use tempfile::{tempdir, TempDir};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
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

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = fl(dir, args);
    assert!(
        out.ok,
        "`freeloader {}` failed: {}",
        args.join(" "),
        out.stderr
    );
    out.stdout
}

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

fn git_ok(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(root: &Path, rel: &str, content: &str) {
    write_bytes(root, rel, content.as_bytes());
}

fn write_bytes(root: &Path, rel: &str, content: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

/// A temp project: the given files are written first, then `freeloader init` runs.
fn project_with(files: &[(&str, &str)]) -> TempDir {
    let dir = tempdir().unwrap();
    for (rel, content) in files {
        write(dir.path(), rel, content);
    }
    ok(dir.path(), &["init"]);
    dir
}

fn resume(dir: &Path) -> String {
    ok(dir, &["resume"])
}

const OBSERVED: &str = "Observed project files (automatic, UNVERIFIED)";

/// The text of one `## heading` section.
fn section<'a>(text: &'a str, title: &str) -> &'a str {
    let marker = format!("## {}", title);
    let start = text
        .find(&marker)
        .unwrap_or_else(|| panic!("no section {:?} in:\n{}", title, text));
    let rest = &text[start..];
    match rest[3..].find("\n## ") {
        Some(end) => &rest[..end + 3],
        None => rest,
    }
}

fn without_timestamp(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with("Generated "))
        .collect::<Vec<&str>>()
        .join("\n")
}

/// Every path under `root` except `.freeloader/`, with file bytes and mtimes.
fn snapshot(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>, Option<SystemTime>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path
                .file_name()
                .map(|n| n == ".freeloader")
                .unwrap_or(false)
            {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path.clone());
                out.push((path, None, meta.modified().ok()));
            } else if meta.is_file() {
                out.push((
                    path.clone(),
                    Some(fs::read(&path).unwrap()),
                    meta.modified().ok(),
                ));
            } else {
                out.push((path, None, None));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

// ---------------------------------------------------------------------------
// Ecosystems
// ---------------------------------------------------------------------------

#[test]
fn a_rust_project_gets_manifest_excerpts_and_structure_but_no_source_bodies() {
    let dir = project_with(&[
        (
            "Cargo.toml",
            "[package]\nname = \"demo-rs\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\n",
        ),
        ("README.md", "# demo-rs\nA demo.\n"),
        ("src/main.rs", "// SRC_BODY_MARKER\nfn main() {}\n"),
        ("src/lib.rs", "pub fn f() {}\n"),
        ("tests/it.rs", "#[test] fn t() {}\n"),
    ]);
    let text = resume(dir.path());
    assert!(text.contains("Detected project type: rust"));
    let observed = section(&text, OBSERVED);
    assert!(observed.contains("`Cargo.toml` (manifest"));
    assert!(observed.contains("name = \"demo-rs\""));
    assert!(observed.contains("`README.md` (documentation"));
    assert!(observed.contains("Top-level folders: src, tests."));
    assert!(observed.contains("Likely entry points (by file name only): src/lib.rs, src/main.rs."));
    assert!(observed.contains(".rs (3)"));
    assert!(
        !text.contains("SRC_BODY_MARKER"),
        "source files are never captured"
    );
}

#[test]
fn a_node_project_is_captured() {
    let dir = project_with(&[
        ("package.json", "{\n  \"name\": \"demo-node\",\n  \"scripts\": { \"start\": \"node src/index.js\" }\n}\n"),
        ("src/index.js", "console.log('NODE_BODY_MARKER');\n"),
        ("node_modules/left-pad/package.json", "{\"name\":\"NODE_MODULES_MARKER\"}\n"),
    ]);
    let text = resume(dir.path());
    assert!(text.contains("Detected project type: node"));
    let observed = section(&text, OBSERVED);
    assert!(observed.contains("\"name\": \"demo-node\""));
    assert!(observed.contains("src/index.js"));
    assert!(!text.contains("NODE_BODY_MARKER") && !text.contains("NODE_MODULES_MARKER"));
}

#[test]
fn a_python_project_is_captured() {
    let dir = project_with(&[
        ("pyproject.toml", "[project]\nname = \"demo-py\"\n"),
        ("requirements.txt", "requests==2.31.0\n"),
        ("main.py", "print('PY_BODY_MARKER')\n"),
        (".venv/lib/site.py", "VENV_MARKER = 1\n"),
    ]);
    let text = resume(dir.path());
    assert!(text.contains("Detected project type: python"));
    let observed = section(&text, OBSERVED);
    assert!(
        observed.contains("`pyproject.toml` (manifest") && observed.contains("name = \"demo-py\"")
    );
    assert!(
        observed.contains("`requirements.txt` (manifest") && observed.contains("requests==2.31.0")
    );
    assert!(observed.contains("main.py"));
    assert!(!text.contains("PY_BODY_MARKER") && !text.contains("VENV_MARKER"));
}

#[test]
fn a_godot_project_is_captured() {
    let dir = project_with(&[
        (
            "project.godot",
            "config_version=5\n\n[application]\n\nconfig/name=\"Demo Game\"\n",
        ),
        ("scenes/main.tscn", "[gd_scene format=3]\n"),
        ("scripts/player.gd", "extends Node # GD_BODY_MARKER\n"),
        (".godot/editor/cache.txt", "GODOT_CACHE_MARKER\n"),
    ]);
    let text = resume(dir.path());
    assert!(text.contains("Detected project type: godot"));
    let observed = section(&text, OBSERVED);
    assert!(
        observed.contains("`project.godot` (manifest")
            && observed.contains("config/name=\"Demo Game\"")
    );
    assert!(observed.contains("scenes/main.tscn"));
    assert!(!text.contains("GD_BODY_MARKER") && !text.contains("GODOT_CACHE_MARKER"));
}

#[test]
fn nested_projects_in_a_monorepo_are_listed() {
    let dir = project_with(&[
        ("web/package.json", "{\"name\":\"web\"}\n"),
        ("api/Cargo.toml", "[package]\nname = \"api\"\n"),
    ]);
    let observed_text = resume(dir.path());
    let observed = section(&observed_text, OBSERVED);
    assert!(
        observed.contains("Nested projects: api (rust), web (node)."),
        "{observed}"
    );
}

// ---------------------------------------------------------------------------
// Empty, non-Git and Git projects
// ---------------------------------------------------------------------------

#[test]
fn an_empty_project_still_gets_an_honest_prompt_with_no_observed_section() {
    let dir = project_with(&[]);
    let out = fl(dir.path(), &["resume"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stderr.contains("nothing is recorded yet"));
    assert!(out.stdout.starts_with("# Resume prompt: "));
    assert!(!out.stdout.contains("Observed project files"));
    assert!(
        !out.stdout.contains(".freeloader"),
        "FREELOADER's own state folder is not reported"
    );
    assert!(out.stdout.contains("## Git state"));
}

#[test]
fn a_non_git_project_is_fully_supported() {
    let dir = project_with(&[("Cargo.toml", "[package]\nname = \"nogit\"\n")]);
    let text = resume(dir.path());
    assert!(section(&text, "Git state").contains("This project is not inside a Git repository."));
    assert!(section(&text, OBSERVED).contains("name = \"nogit\""));
}

#[test]
fn a_git_project_keeps_its_git_section_and_adds_the_observed_one_after_it() {
    if !git_available() {
        eprintln!("skipping: git is not available on PATH");
        return;
    }
    let dir = tempdir().unwrap();
    let d = dir.path();
    git_ok(d, &["init", "-q"]);
    git_ok(d, &["config", "user.email", "test@example.com"]);
    git_ok(d, &["config", "user.name", "Test"]);
    write(d, "Cargo.toml", "[package]\nname = \"withgit\"\n");
    write(d, "README.md", "hello\n");
    git_ok(d, &["add", "."]);
    git_ok(d, &["commit", "-q", "-m", "initial"]);
    ok(d, &["init"]);
    git_ok(d, &["add", ".gitignore"]);
    git_ok(d, &["commit", "-q", "-m", "ignore state"]);
    // A change to a captured file: its *content* is observed, its *diff* is not.
    write(d, "README.md", "hello\nGIT_CHANGE_MARKER\n");

    let text = resume(d);
    let git = section(&text, "Git state");
    assert!(
        git.contains("README.md"),
        "the Git section still reports the change:\n{git}"
    );
    assert!(
        !git.contains("GIT_CHANGE_MARKER"),
        "no file content in the Git section"
    );
    let observed = section(&text, OBSERVED);
    assert!(
        observed.contains("GIT_CHANGE_MARKER"),
        "current file content is observed context"
    );
    assert!(!text.contains("@@") && !text.contains("+hello") && !text.contains("diff --git"));
    assert!(text.find("## Git state").unwrap() < text.find(&format!("## {}", OBSERVED)).unwrap());
    assert!(!text.contains(&d.to_string_lossy().to_string()));
}

// ---------------------------------------------------------------------------
// Sensitive files
// ---------------------------------------------------------------------------

#[test]
fn sensitive_files_are_never_named_or_read_and_secret_values_are_redacted() {
    let dir = project_with(&[
        (
            "Cargo.toml",
            "[package]\nname = \"safe\"\npassword = \"hunter2-VALUE\"\n",
        ),
        (".env", "DB_PASSWORD=ENVFILE_SECRET\n"),
        ("credentials.json", "{\"k\":\"CREDFILE_SECRET\"}\n"),
        ("server.pem", "PEMFILE_SECRET\n"),
        (".ssh/id_rsa", "SSHKEY_SECRET\n"),
        ("secrets/api.toml", "token = \"SECRETDIR_SECRET\"\n"),
    ]);
    let text = resume(dir.path());
    let observed = section(&text, OBSERVED);
    assert!(observed.contains("name = \"safe\""));
    assert!(observed.contains("1 value(s) redacted"));
    assert!(observed.contains("Withheld as sensitive (names not shown): 3 file(s), 2 folder(s)."));
    for leaked in [
        "hunter2-VALUE",
        "ENVFILE_SECRET",
        "CREDFILE_SECRET",
        "PEMFILE_SECRET",
        "SSHKEY_SECRET",
        "SECRETDIR_SECRET",
        ".env",
        "credentials.json",
        "server.pem",
        "id_rsa",
        ".ssh",
        "api.toml",
    ] {
        assert!(
            !text.contains(leaked),
            "{leaked} leaked into the prompt:\n{text}"
        );
    }
}

#[test]
fn sensitive_files_stay_hidden_in_a_git_project_too() {
    if !git_available() {
        eprintln!("skipping: git is not available on PATH");
        return;
    }
    let dir = project_with(&[("Cargo.toml", "[package]\nname = \"g\"\n")]);
    let d = dir.path();
    git_ok(d, &["init", "-q"]);
    write(d, ".env", "GIT_ENV_SECRET\n");
    write(d, "credentials.yaml", "GIT_CRED_SECRET\n");
    let text = resume(d);
    for leaked in ["GIT_ENV_SECRET", "GIT_CRED_SECRET", ".env", "credentials"] {
        assert!(!text.contains(leaked), "{leaked} leaked:\n{text}");
    }
}

// ---------------------------------------------------------------------------
// Size and shape limits
// ---------------------------------------------------------------------------

#[test]
fn very_large_files_are_bounded_or_skipped_and_never_dumped() {
    let big_readme = "README_LINE padding padding padding\n".repeat(10_000); // ~360 KB
    let big_package = format!(
        "{{\n{}  \"tail\": \"TAIL_MARKER\"\n}}\n",
        "  \"k\": 1,\n".repeat(20_000)
    ); // ~200 KB
    let dir = project_with(&[("README.md", &big_readme), ("package.json", &big_package)]);
    let text = resume(dir.path());
    let observed = section(&text, OBSERVED);
    assert!(observed.contains("`README.md` (too large)"), "{observed}");
    assert!(observed.contains("`package.json` (manifest") && observed.contains("rest not shown"));
    assert!(!text.contains("TAIL_MARKER"));
    assert!(text.len() < 8_000, "prompt is {} bytes", text.len());
}

#[test]
fn deep_nesting_is_handled_and_too_deep_manifests_are_ignored() {
    let deep: Vec<String> = (0..30).map(|i| format!("d{i}")).collect();
    let deep_dir = deep.join("/");
    let dir = project_with(&[
        ("Cargo.toml", "[package]\nname = \"deep-root\"\n"),
        (
            &format!("{deep_dir}/package.json"),
            "{\"name\":\"DEEP_MANIFEST_MARKER\"}\n",
        ),
    ]);
    let text = resume(dir.path());
    assert!(section(&text, OBSERVED).contains("name = \"deep-root\""));
    assert!(!text.contains("DEEP_MANIFEST_MARKER"));
    assert!(
        text.contains("INCOMPLETE"),
        "the depth limit must be reported, not hidden"
    );
}

#[test]
fn very_wide_trees_are_flagged_incomplete_and_stay_bounded() {
    let dir = tempdir().unwrap();
    write(dir.path(), "Cargo.toml", "[package]\nname = \"wide\"\n");
    for i in 0..2_100 {
        write(dir.path(), &format!("dir{i:04}/f.txt"), "x\n");
    }
    ok(dir.path(), &["init"]);
    let text = resume(dir.path());
    let observed = section(&text, OBSERVED);
    assert!(observed.contains("INCOMPLETE"));
    assert!(observed.contains("name = \"wide\""));
    assert!(text.len() < 8_000, "prompt is {} bytes", text.len());
}

// ---------------------------------------------------------------------------
// Manual information vs observed information
// ---------------------------------------------------------------------------

#[test]
fn recorded_state_and_observed_files_stay_separate_and_every_section_survives() {
    let dir = tempdir().unwrap();
    let d = dir.path();
    write(d, "Cargo.toml", "[package]\nname = \"both\"\n");
    write(
        d,
        "README.md",
        "README_CLAIM: all tests pass and login is finished.\n",
    );
    ok(d, &["init"]);
    ok(d, &["task", "new", "Build login", "-d", "OAuth flow"]);
    ok(d, &["subtask", "add", "Schema"]);
    ok(d, &["subtask", "set", "1", "done"]);
    ok(d, &["subtask", "add", "Routes", "--ai"]);
    ok(d, &["subtask", "set", "2", "claimed-done"]);
    ok(d, &["decision", "Use SQLite"]);
    ok(d, &["decision", "Use Postgres", "--ai"]);
    ok(d, &["issue", "Flaky CI"]);
    ok(d, &["failed", "Global mutex"]);
    ok(d, &["next", "Write tests"]);
    ok(d, &["checkpoint", "-m", "end of day"]);

    let text = resume(d);
    let headings = [
        "Current objective",
        "Progress on the current objective",
        "Accepted decisions (treat these as constraints)",
        "Known issues (open)",
        "Failed approaches (do not repeat)",
        "Next action",
        "Not yet accepted: AI suggestions (not facts, not decisions)",
        "Verification status",
        "Last checkpoint",
        "Git state",
        OBSERVED,
        "How to continue",
    ];
    let mut last = 0;
    for h in headings {
        let at = text
            .find(&format!("## {}", h))
            .unwrap_or_else(|| panic!("missing section {h}:\n{text}"));
        assert!(at >= last, "section {h} is out of order");
        last = at;
    }
    assert!(
        section(&text, "Accepted decisions (treat these as constraints)").contains("#1 Use SQLite")
    );
    assert!(
        !section(&text, "Accepted decisions (treat these as constraints)").contains("Postgres")
    );
    let verify = section(&text, "Verification status");
    assert!(
        verify.contains("0 task(s), 1 subtask(s)")
            && verify.contains("1 completion claim(s) made by an AI")
    );
    assert!(verify.contains("test status is UNKNOWN"));
    assert!(!verify.contains("README_CLAIM"));
    assert_eq!(
        text.matches("README_CLAIM").count(),
        1,
        "file text appears only in the observed section"
    );
    assert!(section(&text, OBSERVED).contains("README_CLAIM"));
    assert!(section(&text, OBSERVED).contains("not decisions I made"));

    // Earlier slices keep working alongside project files.
    assert!(ok(d, &["status"]).contains("Build login"));
    ok(d, &["checkpoint", "-m", "again"]);
    assert!(resume(d).contains("## Observed project files"));
}

// ---------------------------------------------------------------------------
// Robustness, determinism, read-only behaviour, export
// ---------------------------------------------------------------------------

#[test]
fn odd_project_files_never_stop_resume() {
    let dir = project_with(&[("Cargo.toml", "[package]\nname = \"odd\"\n")]);
    let d = dir.path();
    fs::create_dir_all(d.join("README.md")).unwrap(); // a folder named like a file
    write_bytes(d, "package.json", &[0, 1, 2, 3, 0xFF]); // binary
    write_bytes(d, "pyproject.toml", &[0xFFu8; 200]); // not text
    write(d, "go.mod", ""); // empty
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        symlink(d.join("does-not-exist"), d.join("composer.json")).unwrap(); // dangling link
        write(d, "locked/package.json", "{\"name\":\"LOCKED_MARKER\"}\n");
        fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    }
    let out = fl(d, &["resume"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(out.ok, "resume must succeed: {}", out.stderr);
    assert!(out.stdout.contains("name = \"odd\""));
    assert!(out.stdout.contains("## Current objective"));
}

#[test]
fn repeated_runs_are_identical_and_the_project_is_never_modified() {
    let dir = project_with(&[
        ("Cargo.toml", "[package]\nname = \"stable\"\n"),
        ("README.md", "# stable\n"),
        ("src/main.rs", "fn main() {}\n"),
        (".env", "A=B\n"),
        ("big/package.json", "{\"name\":\"big\"}\n"),
    ]);
    let d = dir.path();
    let before = snapshot(d);
    let first = resume(d);
    let second = resume(d);
    assert_eq!(without_timestamp(&first), without_timestamp(&second));
    assert_eq!(
        before,
        snapshot(d),
        "resume must not create, change or delete any project file"
    );
}

#[test]
fn the_exported_prompt_contains_the_same_observed_section() {
    let dir = project_with(&[("Cargo.toml", "[package]\nname = \"export-me\"\n")]);
    let d = dir.path();
    let printed = resume(d);
    ok(d, &["resume", "--out", "prompt.md"]);
    let exported = fs::read_to_string(d.join("prompt.md")).unwrap();
    assert_eq!(without_timestamp(&printed), without_timestamp(&exported));
    assert!(exported.contains("name = \"export-me\""));
    // A second export refuses to overwrite, exactly as before.
    let again = fl(d, &["resume", "--out", "prompt.md"]);
    assert!(!again.ok);
}

// ---------------------------------------------------------------------------
// Follow-up fixes: project-type line, personal paths, README contents tables
// ---------------------------------------------------------------------------

#[test]
fn git_is_not_reported_as_the_project_type() {
    if !git_available() {
        eprintln!("skipping: git is not available on PATH");
        return;
    }
    // A repository with a real manifest: only the real type is listed.
    let with_manifest = tempdir().unwrap();
    git_ok(with_manifest.path(), &["init", "-q"]);
    write(
        with_manifest.path(),
        "Cargo.toml",
        "[package]\nname = \"typed\"\n",
    );
    ok(with_manifest.path(), &["init"]);
    let text = resume(with_manifest.path());
    assert!(text.contains("Detected project type: rust\n"), "{text}");
    assert!(!text.contains("git, rust") && !text.contains("project type: git"));

    // A repository with nothing recognisable: no project-type line at all.
    let bare = tempdir().unwrap();
    git_ok(bare.path(), &["init", "-q"]);
    ok(bare.path(), &["init"]);
    assert!(!resume(bare.path()).contains("Detected project type"));
}

#[test]
fn personal_paths_are_hidden_and_readme_contents_tables_are_skipped() {
    let toc: String = ["Features", "Architecture", "Getting started", "Tests"]
        .iter()
        .map(|t| format!("- [{t}](#{})\n", t.to_lowercase().replace(' ', "-")))
        .collect();
    let readme = format!(
        "# Sample App\n\nA small inventory system.\n\n## Contents\n\n{toc}\n## Features\nSearch items by name.\n"
    );
    let package = "{\n  \"name\": \"sample-app-server\",\n  \"allowScripts\": {\n    \"file:C:\\\\Users\\\\alice\\\\Downloads\\\\sample app (2)\\\\server\\\\better-sqlite3.tgz\": true\n  }\n}\n";
    let dir = project_with(&[("README.md", &readme), ("server/package.json", package)]);
    let text = resume(dir.path());
    let observed = section(&text, OBSERVED);
    assert!(!text.contains("alice"), "account name leaked:\n{text}");
    assert!(observed.contains("[USER]") && observed.contains("sample-app-server"));
    assert!(observed.contains("[1 value(s) redacted]"));
    assert!(!observed.contains("](#") && !observed.contains("## Contents"));
    assert!(observed.contains("Search items by name."));
}
