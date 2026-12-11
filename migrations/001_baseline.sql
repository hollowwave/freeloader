-- Migration 1: baseline.
-- Only generic project metadata lives here. The task / checkpoint tables arrive in
-- migration 2 (Slice 2) together with the code and tests that use them.
CREATE TABLE meta (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

INSERT INTO meta (key, value)
VALUES ('created_at', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'));
