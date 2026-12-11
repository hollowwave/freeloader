# FREELOADER

A local-first Rust CLI that keeps AI-assisted development resumable. Record your
tasks and decisions, then generate a prompt to paste into a new AI chat when the
old one runs out. No AI APIs and no network calls.

**Status:** early development (0.1.0).

## Build

Needs [Rust](https://rustup.rs) and a C compiler for the bundled SQLite
(on Windows: Visual Studio Build Tools with the C++ workload).

```sh
cargo test
cargo build --release    # add -j 1 if memory is tight
```

The binary is `target/release/freeloader` (`.exe` on Windows). The commands below
assume it is on your PATH.

## Usage

```sh
freeloader init
freeloader task new "Build login" -d "OAuth flow"
freeloader subtask add "Write schema"
freeloader subtask add "Add routes" --ai    # AI suggestion, unconfirmed
freeloader decision "Use SQLite"
freeloader next "Write the schema tests"
freeloader subtask set 1 done
freeloader checkpoint -m "end of day"       # also: checkpoint list|show|restore
freeloader status
freeloader resume                           # print the continuation prompt
freeloader resume --out resume.txt          # or save to a new file
```

Also: `issue`, `failed`, `resolve`, `confirm`, `task list|use|set`.

## What the resume prompt contains

- What you recorded, with unconfirmed AI suggestions and claimed completions labelled.
- Git state, if the project is a Git repository.
- Bounded excerpts of manifests, some config files and documentation, marked unverified.
- Test status as UNKNOWN, because test results are not recorded yet.

## Before you share a prompt

**Read it first.** Redaction of secrets is best-effort and applies to captured
file excerpts, not to the text you record yourself. The `[context]` settings in
`.freeloader/config.toml`, including `exclude`, are not applied yet.
