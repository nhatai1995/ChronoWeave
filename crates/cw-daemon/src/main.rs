use std::fs;
use std::io;
use std::path::PathBuf;

use clap::Parser;
use cw_core::config::{data_dir, CliOverrides, CwConfig};
use cw_daemon::run_daemon_with_shutdown;
use tokio::sync::watch;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "chronoweave-daemon",
    version,
    about = "ChronoWeave Background Watcher & PowerShell Hook Daemon"
)]
struct Args {
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let args = Args::parse();
    let resolved_data_dir = match args.data_dir {
        Some(dir) => dir,
        None => match data_dir() {
            Ok(dir) => dir,
            Err(e) => {
                eprintln!("chronoweave-daemon failed resolving data_dir: {e}");
                std::process::exit(1);
            }
        },
    };

    let logs_dir = resolved_data_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    let file_appender = tracing_appender::rolling::daily(&logs_dir, "daemon.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_env_filter(filter)
        .init();

    let cfg_path = resolved_data_dir.join("config.toml");
    let cfg = match CwConfig::load_with_overrides(Some(&cfg_path), &CliOverrides::default()) {
        Ok(c) => c,
        Err(e) => {
            error!(err = %e, "invalid config");
            std::process::exit(1);
        }
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let ctrlc_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("received Ctrl+C shutdown signal");
            let _ = ctrlc_tx.send(true);
        }
    });

    #[cfg(unix)]
    {
        let term_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{signal, SignalKind};
            if let Ok(mut sig) = signal(SignalKind::terminate()) {
                sig.recv().await;
                info!("received SIGTERM shutdown signal");
                let _ = term_tx.send(true);
            }
        });
        // Ignore SIGHUP so detaching/closing a terminal never terminates the background daemon.
        tokio::spawn(async move {
            use tokio::signal::unix::{signal, SignalKind};
            if let Ok(mut hup) = signal(SignalKind::hangup()) {
                while hup.recv().await.is_some() {}
            }
        });
    }

    #[cfg(windows)]
    if std::env::var_os("CW_ALLOW_ELEVATED_DAEMON").is_none()
        && cw_daemon::security::is_process_elevated().unwrap_or(false)
    {
        error!(
            "refusing to start chronoweave-daemon under an elevated Administrator token; run from a normal user session or set CW_ALLOW_ELEVATED_DAEMON=1"
        );
        eprintln!(
            "error: chronoweave-daemon refuses to run elevated (would lock out normal user shells). Start from a standard terminal or set CW_ALLOW_ELEVATED_DAEMON=1."
        );
        drop(_guard);
        std::process::exit(1);
    }

    info!(data_dir = %resolved_data_dir.display(), "starting chronoweave-daemon");
    match run_daemon_with_shutdown(resolved_data_dir, cfg, shutdown_tx, shutdown_rx).await {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            info!(reason = %e, "chronoweave-daemon singleton already active; exiting cleanly");
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            error!(err = %e, "chronoweave-daemon named pipe permission denied");
            drop(_guard);
            std::process::exit(1);
        }
        Err(e) => {
            error!(err = %e, "chronoweave-daemon exited with error");
            drop(_guard);
            std::process::exit(1);
        }
    }
}
