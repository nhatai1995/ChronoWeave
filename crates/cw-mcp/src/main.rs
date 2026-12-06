mod db_ops;
mod server;

use std::fs;
use std::path::{Path, PathBuf};

use clap::Parser;
use cw_core::config::{data_dir, CliOverrides};
use rmcp::{transport::stdio, ServiceExt};
use tracing_subscriber::EnvFilter;

use crate::db_ops::McpConfig;
use crate::server::ChronoWeaveMcp;

const MAX_LOG_DIR_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Parser)]
#[command(
    name = "chronoweave-mcp",
    version,
    about = "ChronoWeave MCP Server (stdio)"
)]
struct Cli {
    /// Default workspace directory used when tool `workspace_path` is omitted (also reads CW_WORKSPACE env var).
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// SQLite busy timeout override in milliseconds.
    #[arg(long)]
    busy_timeout_ms: Option<u64>,

    /// Default capsule token budget override.
    #[arg(long)]
    default_capsule_tokens: Option<usize>,

    /// Opt-in flag to allow listing and reading capsules across all registered workspaces.
    #[arg(long)]
    allow_all_workspaces: bool,
}

fn init_file_tracing() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let dir = data_dir().ok()?;
    let logs_dir = dir.join("logs");
    fs::create_dir_all(&logs_dir).ok()?;
    prune_logs_to_budget(&logs_dir, MAX_LOG_DIR_BYTES);

    let file_appender = tracing_appender::rolling::daily(&logs_dir, "mcp.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(non_blocking)
        .with_ansi(false)
        .try_init();

    Some(guard)
}

fn prune_logs_to_budget(logs_dir: &Path, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return;
    };
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !name.starts_with("mcp.log") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
                files.push((
                    meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                    meta.len(),
                    path,
                ));
            }
        }
    }
    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(mtime, _, _)| *mtime);
    for (_, len, path) in files {
        if total <= max_bytes {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let _log_guard = init_file_tracing();

    let default_workspace = cli.workspace.or_else(|| {
        std::env::var_os("CW_WORKSPACE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });

    let cfg = McpConfig {
        default_workspace,
        overrides: CliOverrides {
            busy_timeout_ms: cli.busy_timeout_ms,
            default_capsule_tokens: cli.default_capsule_tokens,
            ..Default::default()
        },
        allow_all_workspaces: cli.allow_all_workspaces,
    };

    tracing::info!(
        workspace = ?cfg.default_workspace,
        "starting chronoweave-mcp stdio server"
    );

    let service = ChronoWeaveMcp::new(cfg).serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
