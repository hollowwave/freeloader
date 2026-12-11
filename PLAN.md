# Plan

Goal: keep AI-assisted development resumable. No AI APIs, cloud sync, GUI or
autonomous code changes.

## Done
- `init`, config, database and migrations
- Tasks, decisions, issues, provenance, checkpoints
- `resume`
- Git state and bounded project-file capture

## Next: cleanup
- Apply or reject `[context]` settings
- Redact user-recorded text
- Add recent commits to the Git state

## Proposed (not finalized)
Context intelligence, verification tracking, change tracking, export and
portability, reliability and recovery, release hardening.

## Design rules
- Only the user can mark work `done`; AI claims stay unverified.
- Checkpoints are append-only.
- Built-in sensitive-file exclusions cannot be switched off.
- Non-destructive: never overwrite user files; migrations are forward-only.

## Known limitations
- No task rename or edit; decisions and failed approaches cannot be dismissed.
- Only the root `.gitignore` is read by `init`.
