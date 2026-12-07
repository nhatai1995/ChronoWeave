mod commands;
mod common;
mod daemon_ctl;
mod hook_antigravity;
mod hook_claude;
mod hook_cursor;
mod install;
mod mcp_install;
mod plugin_install;
mod run_cmd;
mod setup_ps;
mod setup_unix;

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use cw_core::config::CliOverrides;

#[derive(Parser)]
#[command(name = "cw", version, about = "ChronoWeave CLI — Causal Context Engine")]
struct Cli {
    #[arg(long, global = true)]
    busy_timeout_ms: Option<u64>,

    #[arg(long, global = true)]
    max_file_bytes: Option<usize>,

    #[arg(long, global = true)]
    default_capsule_tokens: Option<usize>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initializes ChronoWeave tracking for the current (or given) workspace.
    Init {
        path: Option<PathBuf>,
    },
    /// Lifecycle hook adapters and installer.
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// MCP server configuration installer.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Installs the Antigravity ChronoWeave plugin bundle with absolute binary paths.
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Executes a command while teeing stdout/stderr and recording causal links.
    Run {
        #[arg(long)]
        no_checkpoint: bool,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Saves, lists, or deletes lossless working-tree checkpoints in Private CAS.
    Checkpoint {
        label: Option<String>,
        target: Option<String>,
        #[arg(long)]
        list: bool,
        #[arg(long)]
        delete: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Restores working-tree files from a recorded checkpoint.
    Rollback {
        target: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        no_safety_backup: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Compiles and prints the current Work Capsule to stdout.
    Capsule {
        #[arg(long)]
        tokens: Option<usize>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        no_diffs: bool,
    },
    /// Shows a unified causal timeline of edits, commands, failures, handoffs, and checkpoints.
    Log {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        since_hours: Option<u32>,
        #[arg(long, default_value = "all")]
        kind: String,
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Searches causal memory (FTS5 trigram + optional local Ollama hybrid RRF) across errors, commands, files, and handoffs.
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        since_hours: Option<u32>,
        #[arg(long, default_value = "all")]
        kind: String,
        #[arg(long)]
        semantic: bool,
        #[arg(long)]
        fts_only: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Incrementally builds local semantic embeddings via loopback Ollama (opt-in, 100% local).
    Index {
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        ollama_url: Option<String>,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Shows workspace activity, REVERTED counts, source breakdown, storage usage, and capsule token metrics.
    Stats {
        #[arg(long)]
        since_hours: Option<u32>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Checks SQLite WAL, CAS quotas, workspace status, and installed hooks.
    Doctor {
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Pauses hook and run recording for this workspace.
    Pause {
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Resumes hook and run recording for this workspace.
    Resume {
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Permanently deletes recent history or a file's history from SQLite, FTS5, and CAS.
    Forget {
        #[arg(long)]
        last: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Saves an explicit handoff note for the next agent or session.
    Handoff {
        #[arg(long)]
        goal: String,
        #[arg(long)]
        status: String,
        #[arg(long)]
        next_steps: String,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Installs shell prompt hooks (PowerShell/bash/zsh/fish) and starts the daemon.
    Setup {
        #[arg(long, default_value = "auto")]
        shell: String,
        #[arg(long)]
        wrap_build: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        profile: Option<PathBuf>,
        #[arg(long)]
        no_start_daemon: bool,
    },
    /// Manages the background watcher & PowerShell pipe daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Removes ChronoWeave hooks (and optionally purges workspace data).
    Uninstall {
        #[arg(long, default_value = "claude-code")]
        client: String,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        purge_data: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        profile: Option<PathBuf>,
    },
    /// Prints the ChronoWeave CLI version tag.
    Version,
}

#[derive(Subcommand)]
enum HookAction {
    /// Claude Code lifecycle hook entrypoint (reads JSON payload from stdin, always fail-open).
    ClaudeCode {
        event: String,
    },
    /// Antigravity lifecycle hook entrypoint (reads JSON payload from stdin, always fail-open).
    Antigravity {
        event: String,
    },
    /// Cursor lifecycle hook entrypoint (reads JSON payload from stdin, always fail-open).
    Cursor {
        event: String,
    },
    /// Installs ChronoWeave lifecycle hooks safely into client settings.
    Install {
        #[arg(long)]
        client: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Installs chronoweave-mcp into an MCP client config (antigravity, claude-code, codex, cursor, generic-json).
    Install {
        #[arg(long)]
        client: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        global: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        allow_bare_mcp: bool,
    },
}

#[derive(Subcommand)]
enum PluginAction {
    /// Copies the Antigravity plugin bundle into <target> with absolute `cw` and `chronoweave-mcp` paths.
    Install {
        #[arg(long)]
        target: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        allow_bare_mcp: bool,
    },
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Starts chronoweave-daemon silently in the background.
    Start,
    /// Stops a running chronoweave-daemon cleanly.
    Stop,
    /// Reports whether chronoweave-daemon is currently running.
    Status,
    /// Runs retention and CAS disk quota garbage collection now.
    Gc,
    /// Internal fail-open event emitter invoked by bash/zsh/fish shell hooks.
    #[command(hide = true)]
    Emit {
        #[arg(long)]
        event: String,
        #[arg(long)]
        cwd: String,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        exit_code: Option<i32>,
        #[arg(long)]
        duration_ms: Option<i64>,
    },
}

fn main() {
    let cli = Cli::parse();
    let overrides = CliOverrides {
        busy_timeout_ms: cli.busy_timeout_ms,
        max_file_bytes: cli.max_file_bytes,
        default_capsule_tokens: cli.default_capsule_tokens,
        ..Default::default()
    };

    let code = match cli.command {
        Commands::Init { path } => run_unit(commands::cmd_init(path.as_deref(), &overrides)),
        Commands::Hook { action } => match action {
            HookAction::ClaudeCode { event } => {
                hook_claude::run_hook(&event, &overrides);
                0
            }
            HookAction::Antigravity { event } => {
                hook_antigravity::run_hook(&event, &overrides);
                0
            }
            HookAction::Cursor { event } => {
                hook_cursor::run_hook(&event, &overrides);
                0
            }
            HookAction::Install {
                client,
                dry_run,
                global,
                workspace,
            } => run_unit(install::install_hooks(
                &client,
                dry_run,
                global,
                workspace.as_deref(),
            )),
        },
        Commands::Mcp { action } => match action {
            McpAction::Install {
                client,
                dry_run,
                global,
                workspace,
                allow_bare_mcp,
            } => run_unit(mcp_install::install_mcp(
                &client,
                dry_run,
                global,
                workspace.as_deref(),
                allow_bare_mcp,
            )),
        },
        Commands::Plugin { action } => match action {
            PluginAction::Install {
                target,
                dry_run,
                allow_bare_mcp,
            } => run_unit(plugin_install::install_plugin(
                target.as_deref(),
                dry_run,
                allow_bare_mcp,
            )),
        },
        Commands::Run { no_checkpoint, cmd } => {
            run_cmd::execute_run(&cmd, no_checkpoint, &overrides)
        }
        Commands::Checkpoint {
            label,
            target,
            list,
            delete,
            limit,
            workspace,
        } => {
            if let Some(ref raw_del) = delete {
                let trimmed = raw_del.trim();
                if trimmed.is_empty() {
                    run_unit(Err(
                        "checkpoint --delete requires a non-empty checkpoint id or label"
                            .to_string(),
                    ))
                } else if label.is_some() || target.is_some() {
                    run_unit(Err(
                        "unexpected positional argument alongside `--delete`".to_string()
                    ))
                } else {
                    run_unit(commands::cmd_checkpoint(
                        None,
                        false,
                        Some(trimmed),
                        limit,
                        workspace.as_deref(),
                        &overrides,
                    ))
                }
            } else if label.as_deref() == Some("delete") {
                let trimmed_tgt = target.as_deref().map(str::trim).unwrap_or("");
                if trimmed_tgt.is_empty() {
                    run_unit(Err(
                        "usage: cw checkpoint delete <id-or-label>".to_string()
                    ))
                } else {
                    run_unit(commands::cmd_checkpoint(
                        None,
                        false,
                        Some(trimmed_tgt),
                        limit,
                        workspace.as_deref(),
                        &overrides,
                    ))
                }
            } else if let Some(extra) = target {
                run_unit(Err(format!(
                    "unexpected extra argument `{extra}` for `cw checkpoint`"
                )))
            } else {
                run_unit(commands::cmd_checkpoint(
                    label.as_deref(),
                    list,
                    None,
                    limit,
                    workspace.as_deref(),
                    &overrides,
                ))
            }
        }
        Commands::Rollback {
            target,
            dry_run,
            force,
            no_safety_backup,
            workspace,
        } => run_unit(commands::cmd_rollback(
            target.as_deref(),
            dry_run,
            force,
            no_safety_backup,
            workspace.as_deref(),
            &overrides,
        )),
        Commands::Capsule {
            tokens,
            workspace,
            no_diffs,
        } => run_unit(commands::cmd_capsule(
            tokens,
            workspace.as_deref(),
            no_diffs,
            &overrides,
        )),
        Commands::Log {
            limit,
            since_hours,
            kind,
            file,
            json,
            workspace,
        } => run_unit(commands::cmd_log(
            limit,
            since_hours,
            &kind,
            file.as_deref(),
            json,
            workspace.as_deref(),
            &overrides,
        )),
        Commands::Search {
            query,
            limit,
            since_hours,
            kind,
            semantic,
            fts_only,
            json,
            workspace,
        } => run_unit(commands::cmd_search(
            &query,
            limit,
            since_hours,
            &kind,
            semantic,
            fts_only,
            json,
            workspace.as_deref(),
            &overrides,
        )),
        Commands::Index {
            model,
            ollama_url,
            limit,
            force,
            json,
            workspace,
        } => run_unit(commands::cmd_index(
            model.as_deref(),
            ollama_url.as_deref(),
            limit,
            force,
            json,
            workspace.as_deref(),
            &overrides,
        )),
        Commands::Stats {
            since_hours,
            json,
            workspace,
        } => run_unit(commands::cmd_stats(
            since_hours,
            json,
            workspace.as_deref(),
            &overrides,
        )),
        Commands::Doctor { workspace } => {
            if commands::cmd_doctor(workspace.as_deref(), &overrides) {
                0
            } else {
                1
            }
        }
        Commands::Pause { workspace } => {
            run_unit(commands::cmd_pause(workspace.as_deref(), &overrides))
        }
        Commands::Resume { workspace } => {
            run_unit(commands::cmd_resume(workspace.as_deref(), &overrides))
        }
        Commands::Forget {
            last,
            path,
            workspace,
        } => run_unit(commands::cmd_forget(
            last.as_deref(),
            path.as_deref(),
            workspace.as_deref(),
            &overrides,
        )),
        Commands::Handoff {
            goal,
            status,
            next_steps,
            workspace,
        } => run_unit(commands::cmd_handoff(
            &goal,
            &status,
            &next_steps,
            workspace.as_deref(),
            &overrides,
        )),
        Commands::Setup {
            shell,
            wrap_build,
            dry_run,
            profile,
            no_start_daemon,
        } => run_unit(setup_unix::cmd_setup_dispatch(
            &shell,
            wrap_build,
            dry_run,
            profile.as_deref(),
            no_start_daemon,
            &overrides,
        )),
        Commands::Daemon { action } => match action {
            DaemonAction::Start => run_unit(daemon_ctl::cmd_daemon_start(&overrides)),
            DaemonAction::Stop => run_unit(daemon_ctl::cmd_daemon_stop()),
            DaemonAction::Status => run_unit(daemon_ctl::cmd_daemon_status()),
            DaemonAction::Gc => run_unit(daemon_ctl::cmd_daemon_gc(&overrides)),
            DaemonAction::Emit {
                event,
                cwd,
                command,
                source,
                session,
                exit_code,
                duration_ms,
            } => {
                daemon_ctl::cmd_daemon_emit(
                    &event,
                    &cwd,
                    command.as_deref(),
                    source.as_deref(),
                    session.as_deref(),
                    exit_code,
                    duration_ms,
                );
                0
            }
        },
        Commands::Uninstall {
            client,
            global,
            purge_data,
            dry_run,
            workspace,
            profile,
        } => run_unit(install::uninstall_hooks(
            &client,
            global,
            purge_data,
            dry_run,
            workspace.as_deref(),
            profile.as_deref(),
            &overrides,
        )),
        Commands::Version => {
            println!("cw {}", env!("CARGO_PKG_VERSION"));
            0
        }
    };

    if code != 0 {
        std::process::exit(code);
    }
}

fn run_unit(res: Result<(), String>) -> i32 {
    match res {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}
