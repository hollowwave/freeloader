# Changelog

## Unreleased

### Slice 4: project context
- `status` and `resume` report Git state.
- `resume` includes bounded, redacted excerpts of manifests, config files and documentation.
- Sensitive, generated and dependency paths are excluded.

### Slice 3: resume prompt
- `freeloader resume` prints a continuation prompt to stdout (prompt only; notes go to stderr).
- `freeloader resume --out <FILE>` / `-o` saves it to a NEW file; an existing file, folder or link is an
  error with recovery guidance, never overwritten. There is no `--force`.
- Built only from locally saved data: objective, progress, other tasks, accepted decisions, open issues,
  failed approaches, next action, verification status, newest checkpoint (and whether state changed since).
- Provenance: only user-confirmed decisions are "accepted"; unconfirmed AI items are listed once under
  "Not yet accepted"; `claimed_done` is always "NOT verified"; test status is always UNKNOWN (not recorded).
- Bounded and de-duplicated: each item appears once, text clipped at 240 chars, lists capped with
  "(N more not shown)". No absolute paths in the prompt. Read-only; no migration; no new dependency.
- A damaged newest checkpoint degrades to UNKNOWN; an unreadable database is a clear error and no file is written.

### Slice 2: tasks, status, checkpoints
- Migration 2 (baseline untouched): `tasks`, `subtasks`, `entries`, `checkpoints`. DB constraints enforce
  provenance (user items confirmed; only confirmed items can be `done`), one current task, and
  append-only checkpoints (UPDATE/DELETE blocked by triggers).
- New commands: `status`; `task new|list|use|set`; `subtask add|set`; `decision|issue|failed|next`
  (with `--ai`); `resolve`; `confirm`; `checkpoint [-m]`, `checkpoint save|list|show|restore`.
- AI claims of completion are stored as `claimed_done` and reported as UNVERIFIED; only an explicit
  user `set ... done` on a confirmed item completes work.
- Restore is one transaction: automatic backup checkpoint, replace state, verify, record the restore.
- Commands locate the project by walking up to the nearest `.freeloader/`.
- New dependency: `serde_json`.

### Fixed
- `.gitignore` merge treated a negated entry (`!.freeloader/`) as "already ignored". It now follows
  Git's last-match-wins rule, appends the positive rule when the state dir is not effectively ignored,
  no longer trims leading whitespace (significant in Git), and skips a UTF-8 BOM.

### Slice 1: init
- `freeloader init`: creates `.freeloader/` with `config.toml` and `state.db`; idempotent.
- Config: TOML with defaults and validation; never overwritten.
- Database: SQLite via `rusqlite`, forward-only transactional migrations, newer schemas refused,
  non-database files reported without modification.
- Project metadata detection from top-level file names (plus name from Cargo.toml / pyproject.toml).
- `.gitignore`: append-only merge, keeps CRLF, respects existing ignore entries (last match wins), skips non-UTF-8 files.
- Tests: unit tests per module + `tests/init.rs` end-to-end (temp dirs only).
