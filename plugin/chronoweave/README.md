# ChronoWeave Antigravity Plugin

Bundle integrating ChronoWeave lifecycle hooks, MCP causal-memory server, workflow rules, and context skill.

## Prerequisites

Ensure the ChronoWeave binaries are installed on `PATH`:

```powershell
cargo install --path crates/cw-cli --path crates/cw-mcp --path crates/cw-daemon
```

Initialize tracking in any repository:

```powershell
cw init
cw setup --wrap-build
```

## Included Customizations

- `hooks.json` — `SessionStart`, `PreToolUse`, `PostToolUse`, `Stop` hooks wired to `cw hook antigravity <event>`.
- `mcp_config.json` — registers `chronoweave-mcp` over stdio.
- `rules/AGENTS.md` — guidance on checking Work Capsules, file history, and checkpoints.
- `skills/chronoweave-context/SKILL.md` — structured triage, cross-agent handoff, and safe rollback procedure.
