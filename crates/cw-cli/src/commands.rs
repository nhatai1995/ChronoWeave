use std::fs;
use std::path::Path;

use cw_core::checkpoint::{
    create_checkpoint, delete_checkpoint, list_checkpoints, rollback_checkpoint, RollbackOptions,
};
use cw_core::compiler::{compile_capsule, estimate_tokens, CompileOptions};
use cw_core::config::{data_dir, CliOverrides, CwConfig};
use cw_core::db::{forget_by_path, forget_since, register_workspace};
use cw_core::git::current_branch;
use cw_core::graph::{
    find_workspace, reconcile_workspace_offline_changes, save_handoff, set_workspace_paused,
    workspace_stats,
};
use cw_core::ipc::DaemonRequest;

use crate::common::{
    now_ms, open_workspace_ctx, refresh_branch_if_present, require_registered_workspace,
};
use crate::daemon_ctl::{
    find_daemon_binary, send_daemon_request, send_daemon_request_detailed, DaemonIpcError,
};
#[cfg(windows)]
use crate::setup_ps::is_powershell_hook_installed;

pub fn cmd_init(path: Option<&Path>, overrides: &CliOverrides) -> Result<(), String> {
    let mut ctx = open_workspace_ctx(path, overrides)?;
    let branch = current_branch(&ctx.workspace_root);
    let ts = now_ms();
    let ws_id = register_workspace(&mut ctx.conn, &ctx.norm_root, branch.as_deref(), ts)
        .map_err(|e| format!("register workspace failed: {e}"))?;

    println!(
        "Initialized ChronoWeave workspace #{ws_id}: {} (branch: {})",
        ctx.workspace_root.display(),
        branch.as_deref().unwrap_or("unknown")
    );
    println!("Data dir: {}", ctx.data_dir.display());
    Ok(())
}

pub fn cmd_capsule(
    tokens: Option<usize>,
    workspace: Option<&Path>,
    no_diffs: bool,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let mut ctx = open_workspace_ctx(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;
    refresh_branch_if_present(&mut ctx, ws.id);

    let max_tokens = tokens.unwrap_or(ctx.cfg.default_capsule_tokens);
    let capsule = compile_capsule(
        &ctx.conn,
        &ctx.cas,
        ws.id,
        &CompileOptions {
            max_tokens,
            now_ms: now_ms(),
            nonce: None,
            include_diffs: !no_diffs,
        },
    )
    .map_err(|e| format!("compile capsule failed: {e}"))?;

    println!("{capsule}");
    eprintln!(
        "[cw capsule: ~{} / {} estimated tokens]",
        estimate_tokens(&capsule),
        max_tokens
    );
    Ok(())
}

pub fn cmd_pause(workspace: Option<&Path>, overrides: &CliOverrides) -> Result<(), String> {
    let mut ctx = open_workspace_ctx(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;
    set_workspace_paused(&mut ctx.conn, ws.id, true).map_err(|e| e.to_string())?;
    println!("Paused ChronoWeave tracking for {}", ctx.workspace_root.display());
    Ok(())
}

pub fn cmd_resume(workspace: Option<&Path>, overrides: &CliOverrides) -> Result<(), String> {
    let mut ctx = open_workspace_ctx(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;
    set_workspace_paused(&mut ctx.conn, ws.id, false).map_err(|e| e.to_string())?;

    let ws_str = ctx.workspace_root.to_string_lossy().into_owned();
    let reconciled = match send_daemon_request(
        &ctx.data_dir,
        &DaemonRequest::Reconcile { workspace: ws_str },
        1000,
    ) {
        Ok(resp) if resp.ok => resp.message,
        _ => {
            let n = reconcile_workspace_offline_changes(
                &mut ctx.conn,
                &ctx.cas,
                ws.id,
                &ctx.workspace_root,
                now_ms(),
            )
            .map_err(|e| format!("offline reconciliation failed: {e}"))?;
            format!("reconciled {n} offline changes")
        }
    };

    println!(
        "Resumed ChronoWeave tracking for {} ({reconciled})",
        ctx.workspace_root.display()
    );
    Ok(())
}

pub fn cmd_handoff(
    goal: &str,
    status: &str,
    next_steps: &str,
    workspace: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let mut ctx = open_workspace_ctx(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;
    let branch = refresh_branch_if_present(&mut ctx, ws.id);
    let id = save_handoff(
        &mut ctx.conn,
        ws.id,
        branch.as_deref(),
        "user",
        goal,
        status,
        next_steps,
        now_ms(),
    )
    .map_err(|e| format!("save handoff failed: {e}"))?;
    println!("Saved handoff #{id} for {}", ctx.workspace_root.display());
    Ok(())
}

pub fn cmd_checkpoint(
    label: Option<&str>,
    list: bool,
    delete_target: Option<&str>,
    limit: usize,
    workspace: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    if let Some(target) = delete_target {
        let mut ctx = open_workspace_ctx(workspace, overrides)?;
        let ws = require_registered_workspace(&ctx)?;
        let cp = delete_checkpoint(&mut ctx.conn, ws.id, target)
            .map_err(|e| format!("delete checkpoint failed: {e}"))?;
        println!("Deleted checkpoint #{} (label={})", cp.id, cp.label);
        return Ok(());
    }

    if list {
        let ctx = open_workspace_ctx(workspace, overrides)?;
        let ws = require_registered_workspace(&ctx)?;
        let items = list_checkpoints(&ctx.conn, ws.id, limit)
            .map_err(|e| format!("list checkpoints failed: {e}"))?;
        if items.is_empty() {
            println!("No checkpoints recorded for {}.", ctx.workspace_root.display());
            return Ok(());
        }
        for cp in items {
            println!(
                "#{}  label={}  manifest={}  created_at={}",
                cp.id, cp.label, cp.manifest_hash, cp.created_at
            );
        }
        return Ok(());
    }

    let mut ctx = open_workspace_ctx(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;
    let eff_label = label.unwrap_or("manual");
    let report = create_checkpoint(
        &mut ctx.conn,
        &ctx.cas,
        ws.id,
        &ctx.workspace_root,
        eff_label,
        now_ms(),
    )
    .map_err(|e| format!("create checkpoint failed: {e}"))?;

    println!(
        "Created checkpoint #{} (label={}, files={}, skipped={}, manifest={})",
        report.id, report.label, report.file_count, report.skipped_files, report.manifest_hash
    );
    if report.cap_exceeded {
        eprintln!(
            "WARNING: checkpoint safety cap reached; excess dirty files were marked as `skipped` and left untouched."
        );
    }
    Ok(())
}

pub fn cmd_rollback(
    target: Option<&str>,
    dry_run: bool,
    force: bool,
    no_safety_backup: bool,
    workspace: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let mut ctx = open_workspace_ctx(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;
    let opts = RollbackOptions {
        dry_run,
        force,
        create_safety_checkpoint: !no_safety_backup,
    };
    let report = rollback_checkpoint(
        &mut ctx.conn,
        &ctx.cas,
        ws.id,
        &ctx.workspace_root,
        target,
        &opts,
        now_ms(),
    )
    .map_err(|e| format!("rollback failed: {e}"))?;

    let prefix = if report.dry_run { "[dry-run] " } else { "" };
    println!(
        "{prefix}Rollback target: checkpoint #{} ({}) | restored={} reset_to_head={} deleted={} untouched_untracked={} untouched_skipped={} safety_backup={}",
        report.checkpoint_id,
        report.label,
        report.restored_files.len(),
        report.reset_to_head_files.len(),
        report.deleted_files.len(),
        report.untouched_untracked_files.len(),
        report.untouched_skipped_files.len(),
        report
            .safety_checkpoint_id
            .map(|id| format!("#{id}"))
            .unwrap_or_else(|| "none".to_string()),
    );
    for p in &report.restored_files {
        println!("  restore: {p}");
    }
    for p in &report.reset_to_head_files {
        println!("  reset_head: {p}");
    }
    for p in &report.deleted_files {
        println!("  delete: {p}");
    }
    for p in &report.untouched_untracked_files {
        println!("  untouched_untracked (pass --force to delete): {p}");
    }
    for p in &report.untouched_skipped_files {
        println!("  untouched_skipped (binary/non-utf8/oversized): {p}");
    }
    Ok(())
}

pub fn cmd_forget(
    last: Option<&str>,
    path: Option<&str>,
    workspace: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let mut ctx = open_workspace_ctx(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;

    let report = match (last, path) {
        (Some(dur_str), None) => {
            let dur_ms = parse_duration_ms(dur_str)?;
            let cutoff = now_ms().saturating_sub(dur_ms);
            forget_since(&mut ctx.conn, Some(&ctx.cas), ws.id, cutoff)
                .map_err(|e| format!("forget --last failed: {e}"))?
        }
        (None, Some(rel_path)) => forget_by_path(&mut ctx.conn, Some(&ctx.cas), ws.id, rel_path)
            .map_err(|e| format!("forget --path failed: {e}"))?,
        (Some(_), Some(_)) => {
            return Err("specify either `--last <dur>` or `--path <file>`, not both".to_string());
        }
        (None, None) => {
            return Err("specify `--last <dur>` (e.g. 15m) or `--path <file>`".to_string());
        }
    };

    println!(
        "Forgot records ({} unreferenced hashes, {} CAS blobs deleted, checkpoint_completed={}).",
        report.unreferenced_hashes.len(),
        report.deleted_blobs,
        report.checkpoint_completed
    );
    if report.wal_busy {
        eprintln!(
            "WARNING: WAL checkpoint pending (another reader is holding a lock); data will be physically purged once readers close."
        );
    }
    Ok(())
}

pub fn parse_duration_ms(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err(format!("invalid duration `{raw}` (expected e.g. 30s, 15m, 2h, 1d)"));
    }
    let (num_part, unit) = trimmed.split_at(trimmed.len() - 1);
    let val: i64 = num_part
        .parse()
        .map_err(|_| format!("invalid numeric duration in `{raw}`"))?;
    if val <= 0 {
        return Err(format!("duration `{raw}` must be > 0"));
    }
    let mult: i64 = match unit.to_ascii_lowercase().as_str() {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(format!("unsupported duration unit `{unit}` in `{raw}`")),
    };
    val.checked_mul(mult)
        .ok_or_else(|| format!("duration `{raw}` overflows i64"))
}

pub fn cmd_doctor(workspace: Option<&Path>, overrides: &CliOverrides) -> bool {
    let mut healthy = true;

    match data_dir() {
        Ok(dir) => println!("[OK] data_dir: {}", dir.display()),
        Err(e) => {
            eprintln!("[FAIL] data_dir: {e}");
            return false;
        }
    }

    match CwConfig::load_default(overrides) {
        Ok(cfg) => println!(
            "[OK] config: max_file_bytes={}, busy_timeout_ms={}, default_capsule_tokens={}",
            cfg.max_file_bytes, cfg.busy_timeout_ms, cfg.default_capsule_tokens
        ),
        Err(e) => {
            eprintln!("[FAIL] config: {e}");
            return false;
        }
    }

    let ctx = match open_workspace_ctx(workspace, overrides) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[FAIL] workspace/db open: {e}");
            return false;
        }
    };

    let journal: String = ctx
        .conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap_or_default();
    let user_ver: i64 = ctx
        .conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap_or(0);
    let quick: String = ctx
        .conn
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .unwrap_or_else(|e| format!("error: {e}"));

    if journal.eq_ignore_ascii_case("wal") && user_ver >= 1 && quick.eq_ignore_ascii_case("ok") {
        println!("[OK] sqlite: journal={journal}, schema_v={user_ver}, quick_check={quick}");
    } else {
        eprintln!("[FAIL] sqlite: journal={journal}, schema_v={user_ver}, quick_check={quick}");
        healthy = false;
    }

    match ctx.cas.total_size_bytes() {
        Ok(bytes) => {
            let mb = bytes as f64 / (1024.0 * 1024.0);
            println!(
                "[OK] cas: {:.2} MB used (workspace quota {} MB, global quota {} MB)",
                mb, ctx.cfg.cas_workspace_quota_mb, ctx.cfg.cas_global_quota_mb
            );
        }
        Err(e) => {
            eprintln!("[FAIL] cas: {e}");
            healthy = false;
        }
    }

    match find_workspace(&ctx.conn, &ctx.norm_root) {
        Ok(Some(ws)) => {
            let stats = workspace_stats(&ctx.conn, ws.id);
            println!(
                "[OK] workspace: #{} {} (branch={}, paused={})",
                ws.id,
                ctx.workspace_root.display(),
                ws.current_branch.as_deref().unwrap_or("unknown"),
                ws.paused
            );
            if let Ok(st) = stats {
                println!(
                    "[OK] counts: revisions={}, commands={}, unresolved_failures={}, handoffs={}",
                    st.revision_count, st.command_count, st.unresolved_failures, st.handoff_count
                );
            }
        }
        Ok(None) => {
            println!(
                "[WARN] workspace `{}` not initialized (run `cw init`)",
                ctx.workspace_root.display()
            );
        }
        Err(e) => {
            eprintln!("[FAIL] workspace lookup: {e}");
            healthy = false;
        }
    }

    let local_hooks = ctx
        .workspace_root
        .join(".claude")
        .join("settings.local.json");
    let has_claude_hooks = fs::read_to_string(&local_hooks)
        .map(|s| s.contains("hook claude-code"))
        .unwrap_or(false);
    if has_claude_hooks {
        println!("[OK] claude-code hooks: installed in {}", local_hooks.display());
    } else {
        println!(
            "[WARN] claude-code hooks: not found in {} (run `cw hook install --client claude-code`)",
            local_hooks.display()
        );
    }

    let agy_hooks = ctx.workspace_root.join(".agents").join("hooks.json");
    let has_agy_hooks = fs::read_to_string(&agy_hooks)
        .map(|s| s.contains("hook antigravity"))
        .unwrap_or(false);
    if has_agy_hooks {
        println!("[OK] antigravity hooks: installed in {}", agy_hooks.display());
    } else {
        println!(
            "[WARN] antigravity hooks: not found in {} (run `cw hook install --client antigravity`)",
            agy_hooks.display()
        );
    }

    let cursor_hooks = ctx.workspace_root.join(".cursor").join("hooks.json");
    let has_cursor_hooks = fs::read_to_string(&cursor_hooks)
        .map(|s| s.contains("hook cursor"))
        .unwrap_or(false);
    if has_cursor_hooks {
        println!("[OK] cursor hooks: installed in {}", cursor_hooks.display());
    } else {
        println!(
            "[WARN] cursor hooks: not found in {} (run `cw hook install --client cursor`)",
            cursor_hooks.display()
        );
    }

    let mcp_name = if cfg!(windows) {
        "chronoweave-mcp.exe"
    } else {
        "chronoweave-mcp"
    };
    let mcp_found = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join(mcp_name)))
        .is_some_and(|p| p.exists());
    if mcp_found {
        println!("[OK] mcp binary: {mcp_name} found alongside cw");
    } else {
        println!("[WARN] mcp binary: {mcp_name} not found alongside cw");
    }

    if find_daemon_binary().is_some() {
        println!("[OK] daemon binary: chronoweave-daemon found alongside cw");
    } else {
        println!("[WARN] daemon binary: chronoweave-daemon not found alongside cw");
    }

    match send_daemon_request_detailed(&ctx.data_dir, &DaemonRequest::Status, 250) {
        Ok(resp) if resp.ok => println!(
            "[OK] daemon: {} (pid={}, watched_workspaces={})",
            resp.message,
            resp.pid.unwrap_or(0),
            resp.watched_workspaces.unwrap_or(0)
        ),
        Ok(resp) => println!("[WARN] daemon: {}", resp.message),
        Err(DaemonIpcError::AccessDenied(e)) => {
            println!("[WARN] daemon: access denied ({e})");
        }
        Err(DaemonIpcError::TimedOut(e)) => {
            println!("[WARN] daemon: unresponsive/timed out ({e})");
        }
        Err(DaemonIpcError::NotRunning(_)) | Err(DaemonIpcError::Other(_)) => {
            println!("[WARN] daemon: stopped (run `cw daemon start` or `cw setup`)");
        }
    }

    #[cfg(windows)]
    {
        if let Some(ps_path) = is_powershell_hook_installed() {
            println!("[OK] powershell hook: installed in {}", ps_path.display());
        } else {
            println!("[WARN] powershell hook: not found (run `cw setup`)");
        }
    }
    #[cfg(not(windows))]
    {
        let unix_hooks = crate::setup_unix::is_unix_shell_hook_installed();
        if unix_hooks.is_empty() {
            println!("[WARN] unix shell hooks: not found in bash/zsh/fish profiles (run `cw setup`)");
        } else {
            for (sh, path) in unix_hooks {
                println!("[OK] {} hook: installed in {}", sh.as_str(), path.display());
            }
        }
    }

    healthy
}
