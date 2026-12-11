-- Migration 2: task management, provenance, and append-only checkpoints.
--
-- Provenance rules enforced by the database itself (not only by application code):
--   * items created by the user are always confirmed;
--   * an item can only be 'done' if the user has confirmed it;
--   * 'claimed_done' is the state for "an AI says this is finished" and is NOT completion.

CREATE TABLE tasks (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    title       TEXT    NOT NULL CHECK (length(trim(title)) > 0),
    description TEXT    NOT NULL DEFAULT '',
    status      TEXT    NOT NULL DEFAULT 'todo'
                CHECK (status IN ('todo', 'in_progress', 'blocked', 'claimed_done', 'done', 'abandoned')),
    source      TEXT    NOT NULL CHECK (source IN ('user', 'ai_suggested')),
    confirmed   INTEGER NOT NULL CHECK (confirmed IN (0, 1)),
    is_current  INTEGER NOT NULL DEFAULT 0 CHECK (is_current IN (0, 1)),
    created_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    updated_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    CHECK (source <> 'user' OR confirmed = 1),
    CHECK (status <> 'done' OR confirmed = 1)
);

-- At most one current task.
CREATE UNIQUE INDEX tasks_one_current ON tasks (is_current) WHERE is_current = 1;

CREATE TABLE subtasks (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER NOT NULL REFERENCES tasks (id),
    title      TEXT    NOT NULL CHECK (length(trim(title)) > 0),
    status     TEXT    NOT NULL DEFAULT 'todo'
               CHECK (status IN ('todo', 'in_progress', 'blocked', 'claimed_done', 'done', 'abandoned')),
    source     TEXT    NOT NULL CHECK (source IN ('user', 'ai_suggested')),
    confirmed  INTEGER NOT NULL CHECK (confirmed IN (0, 1)),
    created_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    updated_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    CHECK (source <> 'user' OR confirmed = 1),
    CHECK (status <> 'done' OR confirmed = 1)
);

CREATE INDEX subtasks_by_task ON subtasks (task_id);

-- Decisions, issues, failed approaches and next actions share one table.
-- Next actions are appended; the newest one for a task is the current recommendation.
CREATE TABLE entries (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    kind       TEXT    NOT NULL CHECK (kind IN ('decision', 'issue', 'failed_approach', 'next_action')),
    task_id    INTEGER REFERENCES tasks (id),
    text       TEXT    NOT NULL CHECK (length(trim(text)) > 0),
    source     TEXT    NOT NULL CHECK (source IN ('user', 'ai_suggested')),
    confirmed  INTEGER NOT NULL CHECK (confirmed IN (0, 1)),
    resolved   INTEGER NOT NULL DEFAULT 0 CHECK (resolved IN (0, 1)),
    created_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    updated_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    CHECK (source <> 'user' OR confirmed = 1),
    CHECK (kind = 'issue' OR resolved = 0),
    CHECK (kind <> 'next_action' OR task_id IS NOT NULL)
);

CREATE INDEX entries_by_kind ON entries (kind, id);

-- Checkpoints are immutable snapshots (JSON) of tasks, subtasks and entries.
CREATE TABLE checkpoints (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    message       TEXT    NOT NULL DEFAULT '',
    snapshot      TEXT    NOT NULL CHECK (length(snapshot) > 0),
    restored_from INTEGER REFERENCES checkpoints (id),
    created_at    TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);

CREATE TRIGGER checkpoints_no_update BEFORE UPDATE ON checkpoints
BEGIN
    SELECT RAISE(ABORT, 'checkpoints are append-only: history cannot be modified');
END;

CREATE TRIGGER checkpoints_no_delete BEFORE DELETE ON checkpoints
BEGIN
    SELECT RAISE(ABORT, 'checkpoints are append-only: history cannot be deleted');
END;
