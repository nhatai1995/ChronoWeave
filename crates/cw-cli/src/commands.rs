use std::fs;
use std::path::Path;

use cw_core::checkpoint::{
    create_checkpoint, delete_checkpoint, list_checkpoints, rollback_checkpoint, RollbackOptions,
};
use cw_core::compiler::{compile_capsule, estimate_tokens, CompileOptions};
use cw_core::config::{data_dir, CliOverrides, CwConfig};
use cw_core::db::{forget_by_path, forget_since, normalize_rel_path, register_workspace};
use cw_core::git::current_branch;
use cw_core::graph::{
    find_workspace, reconcile_workspace_offline_changes, save_handoff, set_workspace_paused,
    workspace_stats,
};
use cw_core::ipc::DaemonRequest;
use cw_core::query::{
    format_relative_age, query_detailed_stats, query_hybrid_search_hits, query_timeline,
    HybridMode, SearchKindFilter, SearchQuery, TimelineKindFilter, TimelineQuery,
};
use cw_core::semantic::{count_workspace_embeddings, index_workspace_embeddings};

use crate::common::{
    now_ms, open_workspace_ctx, open_workspace_ctx_readonly, refresh_branch_if_present,
    require_registered_workspace, safe_rel_path,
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

fn validate_filter_rel_path(workspace_root: &Path, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--file path must not be empty".to_string());
    }
    if let Some(rel) = safe_rel_path(workspace_root, trimmed) {
        return Ok(rel);
    }
    // Allow historical/deleted relative paths strictly inside the workspace (no traversal or drives).
    let p = Path::new(trimmed);
    if p.is_absolute()
        || trimmed.contains(':')
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "refusing file path outside workspace: `{trimmed}`"
        ));
    }
    let norm = normalize_rel_path(trimmed);
    if norm.is_empty() || norm == "." {
        return Err(format!("invalid relative file path: `{trimmed}`"));
    }
    Ok(norm)
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_log(
    limit: usize,
    since_hours: Option<u32>,
    kind_raw: &str,
    file: Option<&str>,
    json_out: bool,
    workspace: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let kind = TimelineKindFilter::parse(kind_raw)?;
    let ctx = open_workspace_ctx_readonly(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;
    let rel_filter = match file {
        Some(raw) => Some(validate_filter_rel_path(&ctx.workspace_root, raw)?),
        None => None,
    };

    let now = now_ms();
    let entries = query_timeline(
        &ctx.conn,
        ws.id,
        &TimelineQuery {
            limit,
            since_hours,
            now_ms: now,
            kind,
            rel_path: rel_filter.as_deref(),
        },
    )
    .map_err(|e| format!("query timeline failed: {e}"))?;

    if json_out {
        let payload = serde_json::json!({
            "workspace_id": ws.id,
            "workspace": ctx.workspace_root.display().to_string(),
            "kind": kind.as_str(),
            "since_hours": since_hours,
            "file": rel_filter,
            "count": entries.len(),
            "entries": entries,
        });
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serialize json failed: {e}"))?;
        println!("{text}");
        return Ok(());
    }

    if entries.is_empty() {
        println!(
            "No causal timeline entries for {} (kind={}).",
            ctx.workspace_root.display(),
            kind.as_str()
        );
        return Ok(());
    }

    for entry in &entries {
        let age = format_relative_age(now, entry.created_at_ms);
        let src = entry.source.as_deref().unwrap_or("-");
        let mut tags = Vec::new();
        if let Some(ref st) = entry.status {
            if entry.kind == "cmd" {
                if let Some(code) = entry.exit_code {
                    tags.push(format!("{st} exit={code}"));
                } else {
                    tags.push(st.clone());
                }
            }
        }
        if let Some(dur) = entry.duration_ms {
            if dur > 0 {
                tags.push(format!("{dur}ms"));
            }
        }
        if let Some(rev_by) = entry.reverted_by_rev_id {
            tags.push(format!("REVERTED by rev #{rev_by}"));
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        println!(
            "{} ({:>8})  {:10} #{:<5} ({})  {}{}",
            entry.created_at_utc, age, entry.kind, entry.id, src, entry.summary, tag_str
        );
        if let Some(ref err_line) = entry.error_excerpt {
            println!("    error: {err_line}");
        }
        if !entry.causal_links.is_empty() {
            let links = entry
                .causal_links
                .iter()
                .map(|l| format!("{}->{}#{}", l.relation, l.peer_type, l.peer_id))
                .collect::<Vec<_>>()
                .join(", ");
            println!("    links: {links}");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_search(
    query: &str,
    limit: usize,
    since_hours: Option<u32>,
    kind_raw: &str,
    semantic: bool,
    fts_only: bool,
    json_out: bool,
    workspace: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    if semantic && fts_only {
        return Err("cannot pass both `--semantic` and `--fts-only`".to_string());
    }
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("search query must not be empty".to_string());
    }
    let kind = SearchKindFilter::parse(kind_raw)?;
    let ctx = open_workspace_ctx_readonly(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;

    let mode = if fts_only {
        HybridMode::FtsOnly
    } else if semantic {
        HybridMode::ForceSemantic
    } else {
        HybridMode::Auto
    };

    let now = now_ms();
    let result = query_hybrid_search_hits(
        &ctx.conn,
        ws.id,
        &SearchQuery {
            keyword: trimmed,
            limit,
            since_hours,
            now_ms: now,
            kind,
        },
        &ctx.cfg.semantic,
        mode,
    )
    .map_err(|e| format!("search memory failed: {e}"))?;

    if json_out {
        let text = serde_json::to_string_pretty(&result)
            .map_err(|e| format!("serialize json failed: {e}"))?;
        println!("{text}");
        return Ok(());
    }

    if let Some(ref reason) = result.semantic_fallback_reason {
        if semantic {
            eprintln!("[cw search: semantic fallback to FTS5 ({reason})]");
        }
    }

    if result.hits.is_empty() {
        println!("No causal memory matches for `{trimmed}`.");
        return Ok(());
    }

    let mode_tag = if result.semantic_used {
        "hybrid-rrf"
    } else {
        "fts5"
    };
    println!(
        "Found {} match(es) for `{}` (kind={}, mode={}):",
        result.count, result.query, result.kind, mode_tag
    );
    for hit in &result.hits {
        let ts = hit.created_at_utc.as_deref().unwrap_or("unknown-time");
        let age = hit
            .created_at_ms
            .map(|t| format!(" ({})", format_relative_age(now, t)))
            .unwrap_or_default();
        let src = hit.source.as_deref().unwrap_or("-");
        println!(
            "- [{} #{} | {}] {}{} ({}): {}",
            hit.entity_type, hit.entity_id, hit.score_source, ts, age, src, hit.preview
        );
    }
    Ok(())
}

pub fn cmd_index(
    model_override: Option<&str>,
    ollama_url_override: Option<&str>,
    limit: usize,
    force: bool,
    json_out: bool,
    workspace: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let mut ctx = open_workspace_ctx(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;

    let mut sem_cfg = ctx.cfg.semantic.clone();
    if let Some(m) = model_override {
        sem_cfg.model = m.trim().to_string();
    }
    if let Some(u) = ollama_url_override {
        sem_cfg.ollama_url = u.trim().to_string();
    }
    sem_cfg.validate().map_err(|e| e.to_string())?;

    let report = index_workspace_embeddings(&mut ctx.conn, ws.id, &sem_cfg, limit, force, now_ms())?;

    if json_out {
        let text = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("serialize json failed: {e}"))?;
        println!("{text}");
    } else {
        println!(
            "Indexed semantic embeddings for {} (model={}, url={}): scanned={}, indexed={}, skipped={}, failed={}, remaining={}",
            ctx.workspace_root.display(),
            report.model,
            report.ollama_url,
            report.scanned,
            report.indexed,
            report.skipped_up_to_date,
            report.failed,
            report.remaining
        );
        if let Some(ref err) = report.first_error {
            eprintln!("first error: {err}");
        }
    }

    if report.indexed == 0 && report.failed > 0 {
        return Err(report
            .first_error
            .unwrap_or_else(|| "failed indexing semantic embeddings".to_string()));
    }
    Ok(())
}

pub fn cmd_stats(
    since_hours: Option<u32>,
    json_out: bool,
    workspace: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let ctx = open_workspace_ctx_readonly(workspace, overrides)?;
    let ws = require_registered_workspace(&ctx)?;
    let db_path = ctx.data_dir.join("graph.db");
    let stats = query_detailed_stats(
        &ctx.conn,
        &ctx.cas,
        &db_path,
        &ws,
        since_hours,
        now_ms(),
        ctx.cfg.default_capsule_tokens,
    )
    .map_err(|e| format!("compute workspace stats failed: {e}"))?;

    if json_out {
        let text = serde_json::to_string_pretty(&stats)
            .map_err(|e| format!("serialize json failed: {e}"))?;
        println!("{text}");
        return Ok(());
    }

    let window_label = since_hours
        .map(|h| format!("last {h}h"))
        .unwrap_or_else(|| "all time".to_string());
    println!(
        "Workspace #{}: {} (branch={}, paused={}, window={})",
        stats.workspace_id,
        ctx.workspace_root.display(),
        stats.branch,
        stats.paused,
        window_label
    );
    println!(
        "Revisions : {} total ({} REVERTED dead ends)",
        stats.revisions_total, stats.reverted_revisions
    );
    println!(
        "Commands  : {} total ({} passed, {} failed, {} resolved, {} flaky)",
        stats.commands_total,
        stats.commands_passed,
        stats.commands_failed,
        stats.commands_resolved,
        stats.commands_flaky
    );
    println!(
        "Context   : {} causal links, {} checkpoints, {} handoffs, {} sessions",
        stats.causal_links_total,
        stats.checkpoints_total,
        stats.handoffs_total,
        stats.sessions_total
    );
    println!(
        "Capsule   : ~{} / {} estimated tokens",
        stats.capsule_estimated_tokens, stats.capsule_budget_tokens
    );
    println!(
        "Storage   : CAS {:.2} MB, DB+WAL {:.2} MB",
        stats.cas_bytes as f64 / (1024.0 * 1024.0),
        stats.db_bytes as f64 / (1024.0 * 1024.0)
    );
    if !stats.sources.is_empty() {
        let summary = stats
            .sources
            .iter()
            .map(|s| format!("{} ({}e/{}c)", s.source, s.revisions, s.commands))
            .collect::<Vec<_>>()
            .join(", ");
        println!("Sources   : {summary}");
    }
    if !stats.top_files.is_empty() {
        println!("Top files :");
        for f in &stats.top_files {
            println!(
                "  - {} ({} revs, {} reverted, +{}/-{})",
                f.rel_path, f.revisions, f.reverted, f.lines_added, f.lines_removed
            );
        }
    }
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
            let emb_count = count_workspace_embeddings(&ctx.conn, ws.id, &ctx.cfg.semantic.model);
            if ctx.cfg.semantic.enabled {
                println!(
                    "[OK] semantic: enabled (model={}, url={}, embeddings={})",
                    ctx.cfg.semantic.model, ctx.cfg.semantic.ollama_url, emb_count
                );
            } else {
                println!(
                    "[OK] semantic: disabled (opt-in, model={}, embeddings={})",
                    ctx.cfg.semantic.model, emb_count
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
