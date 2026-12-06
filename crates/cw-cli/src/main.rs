use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use serde::Serialize;

#[derive(Parser)]
#[command(name = "cw", version, about = "ChronoWeave CLI (M0 Spike)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Records raw hook payloads from AI clients into JSONL fixtures (always fail-open).
    HookProbe {
        #[arg(long)]
        client: String,
        #[arg(long)]
        event: String,
        #[arg(long, default_value = "fixtures/hook_probes")]
        out_dir: PathBuf,
    },
    /// Prints the M0 version tag.
    Version,
}

#[derive(Serialize)]
struct ProbeRecord {
    timestamp_ms: u128,
    client: String,
    event: String,
    cwd: String,
    raw_len: usize,
    payload: serde_json::Value,
}

fn run_hook_probe(client: String, event: String, out_dir: PathBuf) {
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);

    let payload = serde_json::from_str::<serde_json::Value>(&raw)
        .unwrap_or_else(|_| serde_json::Value::String(raw.clone()));

    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let record = ProbeRecord {
        timestamp_ms,
        client: client.clone(),
        event: event.clone(),
        cwd,
        raw_len: raw.len(),
        payload,
    };

    if let Ok(line) = serde_json::to_string(&record) {
        if fs::create_dir_all(&out_dir).is_ok() {
            let safe_client = sanitize_filename(&client);
            let safe_event = sanitize_filename(&event);
            let file_path = out_dir.join(format!("{safe_client}_{safe_event}.jsonl"));
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(file_path) {
                let _ = writeln!(file, "{line}");
            }
        }
    }

    println!("{{}}");
}

fn sanitize_filename(input: &str) -> String {
    input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::HookProbe {
            client,
            event,
            out_dir,
        } => run_hook_probe(client, event, out_dir),
        Commands::Version => println!("cw 0.1.0-m0"),
    }
}
