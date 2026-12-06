# ChronoWeave Context & Checkpoint Guidelines

When starting work or resuming after another agent or terminal session:

1. Call `get_work_capsule` for the active workspace to inspect recent failures, dirty files, reverted edits, and handoffs before searching the whole repository.
2. When investigating a broken build or failing test, check `get_recent_failures` and `trace_file_history` on the implicated file paths so you do not repeat an already-reverted attempt.
3. Before risky refactors or multi-file rewrites, run `cw checkpoint "<label>"` (or rely on `cw run`'s automatic pre-run checkpoint). Use `cw rollback --dry-run` before rolling back.
4. At natural stopping points or session handovers, save a concise note via `save_session_handoff` covering goal, current status, and next steps.
