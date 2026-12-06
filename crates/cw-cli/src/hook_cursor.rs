use std::collections::HashSet;
use std::io::Read;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use cw_core::config::CliOverrides;
use cw_core::git::git_dirty_files;
use cw_core::graph::{
    capture_file_revision, find_workspace, record_command_run, save_handoff, upsert_session,
    workspace_stats, NewCommandRun,
};
use cw_core::ipc::DaemonRequest;
use cw_core::redactor::SecretRedactor;
use rusqlite::params;
use serde_json::Value;

use crate::common::{
    log_hook_error, now_ms, open_workspace_ctx_hook, refresh_branch_if_present, safe_rel_path,
    WorkspaceCtx,
};
use crate::daemon_ctl::send_daemon_request_detailed;

/// Entrypoint for `cw hook cursor <event>`. Always fail-open: never panics or exits non-zero,
/// and always prints valid Cursor hook JSON to stdout.
pub fn run_hook(event: &str, overrides: &CliOverrides) {
    let ev = canonical_event_name(event);
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);

    let caught = panic::catch_unwind(AssertUnwindSafe(|| run_hook_inner(&ev, &raw, overrides)));
    match caught {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            log_hook_error(None, &format!("cursor:{ev}"), &err);
        }
        Err(_) => {
            log_hook_error(None, &format!("cursor:{ev}"), "hook panicked (fail-open)");
        }
    }

    println!("{}", default_fail_open_json(&ev));
}

fn default_fail_open_json(event: &str) -> &'static str {
    match event {
        "beforeSubmitPrompt" => r#"{"continue":true}"#,
        _ => "{}",
    }
}

fn canonical_event_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "beforeshellexecution" => "beforeShellExecution".to_string(),
        "aftershellexecution" => "afterShellExecution".to_string(),
        "afterfileedit" => "afterFileEdit".to_string(),
        "beforesubmitprompt" => "beforeSubmitPrompt".to_string(),
        "sessionstart" => "sessionStart".to_string(),
        "stop" => "stop".to_string(),
        _ => raw.to_string(),
    }
}

fn run_hook_inner(event: &str, raw_stdin: &str, overrides: &CliOverrides) -> Result<(), String> {
    let payload: Value = if raw_stdin.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(raw_stdin).map_err(|e| format!("invalid json stdin: {e}"))?
    };

    let ws_hint = resolve_cursor_workspace_hint(&payload);
    let readonly = event == "beforeShellExecution";

    let Some(mut ctx) = open_workspace_ctx_hook(ws_hint.as_deref(), overrides, readonly)? else {
        return Ok(());
    };
    let Some(ws) = find_workspace(&ctx.conn, &ctx.norm_root).map_err(|e| e.to_string())? else {
        return Ok(());
    };
    if ws.paused {
        return Ok(());
    }

    let ts = now_ms();
    let conv_id = extract_cursor_session_id(&payload);

    match event {
        "beforeShellExecution" => {
            let cmd = payload
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let cwd = extract_cwd_or_root(&payload, &ctx);
            let _ = send_daemon_request_detailed(
                &ctx.data_dir,
                &DaemonRequest::Flush {
                    workspace: Some(ctx.norm_root.clone()),
                },
                150,
            );
            if !cmd.trim().is_empty() {
                let _ = send_daemon_request_detailed(
                    &ctx.data_dir,
                    &DaemonRequest::ShellCmdStart {
                        cwd,
                        command: cmd,
                        shell_session_id: conv_id.map(str::to_string),
                        started_at: Some(ts),
                    },
                    150,
                );
            }
            Ok(())
        }
        "afterShellExecution" => handle_after_shell_execution(
            &mut ctx,
            ws.id,
            ws.current_branch.as_deref(),
            conv_id,
            &payload,
            ts,
        ),
        "afterFileEdit" => handle_after_file_edit(
            &mut ctx,
            ws.id,
            ws.current_branch.as_deref(),
            conv_id,
            &payload,
            ts,
        ),
        "beforeSubmitPrompt" | "sessionStart" => {
            let branch = refresh_branch_if_present(&mut ctx, ws.id).or(ws.current_branch);
            let _ = upsert_session(
                &mut ctx.conn,
                ws.id,
                Some("cursor"),
                conv_id,
                branch.as_deref(),
                ts,
            );
            Ok(())
        }
        "stop" => {
            let branch = refresh_branch_if_present(&mut ctx, ws.id).or(ws.current_branch);
            let _ = upsert_session(
                &mut ctx.conn,
                ws.id,
                Some("cursor"),
                conv_id,
                branch.as_deref(),
                ts,
            );
            handle_auto_handoff(&mut ctx, ws.id, branch.as_deref(), &payload, ts)
        }
        _ => Ok(()),
    }
}

fn handle_after_shell_execution(
    ctx: &mut WorkspaceCtx,
    ws_id: i64,
    branch: Option<&str>,
    conv_id: Option<&str>,
    payload: &Value,
    ts: i64,
) -> Result<(), String> {
    let command = payload
        .get("command")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if command.is_empty() {
        return Ok(());
    }

    let _ = send_daemon_request_detailed(
        &ctx.data_dir,
        &DaemonRequest::Flush {
            workspace: Some(ctx.norm_root.clone()),
        },
        150,
    );

    let session_id = upsert_session(
        &mut ctx.conn,
        ws_id,
        Some("cursor"),
        conv_id,
        branch,
        ts,
    )
    .map_err(|e| e.to_string())?;

    let dur = payload
        .get("duration_ms")
        .or_else(|| payload.get("durationMs"))
        .or_else(|| payload.get("duration"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f.round() as i64))
        })
        .unwrap_or(0)
        .max(0);
    let started_at = ts.saturating_sub(dur);

    let exit_code = extract_exit_code(payload);
    let output = extract_shell_output(payload);
    let cwd = extract_cwd_or_root(payload, ctx);

    record_command_run(
        &mut ctx.conn,
        &NewCommandRun {
            workspace_id: ws_id,
            session_id: Some(session_id),
            source: "cursor",
            agent_session_id: conv_id,
            shell_session_id: None,
            command_raw: command,
            cwd: &cwd,
            exit_code: Some(exit_code),
            started_at,
            ended_at: Some(ts),
            duration_ms: dur,
            raw_output: &output,
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn handle_after_file_edit(
    ctx: &mut WorkspaceCtx,
    ws_id: i64,
    branch: Option<&str>,
    conv_id: Option<&str>,
    payload: &Value,
    ts: i64,
) -> Result<(), String> {
    let mut raw_paths: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    if let Some(p) = payload
        .get("file_path")
        .or_else(|| payload.get("path"))
        .and_then(|v| v.as_str())
    {
        if seen.insert(p) {
            raw_paths.push(p);
        }
    }
    if let Some(edits) = payload.get("edits").and_then(|v| v.as_array()) {
        for edit in edits {
            if let Some(p) = edit
                .get("file_path")
                .or_else(|| edit.get("path"))
                .and_then(|v| v.as_str())
            {
                if seen.insert(p) {
                    raw_paths.push(p);
                }
            }
        }
    }

    if raw_paths.is_empty() {
        return Ok(());
    }

    let session_id = upsert_session(
        &mut ctx.conn,
        ws_id,
        Some("cursor"),
        conv_id,
        branch,
        ts,
    )
    .map_err(|e| e.to_string())?;

    for raw_file in raw_paths {
        let Some(rel_path) = safe_rel_path(&ctx.workspace_root, raw_file) else {
            continue;
        };
        let _ = capture_file_revision(
            &mut ctx.conn,
            &ctx.cas,
            ws_id,
            &ctx.workspace_root,
            Some(session_id),
            "cursor",
            conv_id,
            &rel_path,
            None,
            ts,
        );
    }

    Ok(())
}

fn handle_auto_handoff(
    ctx: &mut WorkspaceCtx,
    ws_id: i64,
    branch: Option<&str>,
    payload: &Value,
    ts: i64,
) -> Result<(), String> {
    let stats = workspace_stats(&ctx.conn, ws_id).map_err(|e| e.to_string())?;
    if !stats.has_meaningful_state {
        return Ok(());
    }

    let dirty_list: Vec<String> = git_dirty_files(&ctx.workspace_root)
        .unwrap_or_default()
        .into_iter()
        .take(5)
        .map(|d| d.rel_path)
        .collect();

    let prompt_goal = payload
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(|s| SecretRedactor::global().redact(s).text)
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(180).collect::<String>());

    let goal = prompt_goal.unwrap_or_else(|| {
        if dirty_list.is_empty() {
            "Continue active Cursor workspace task".to_string()
        } else {
            format!("Cursor session work on {}", dirty_list.join(", "))
        }
    });

    let status = format!(
        "{} revisions, {} commands, {} unresolved failures",
        stats.revision_count, stats.command_count, stats.unresolved_failures
    );

    let last_fail: Option<String> = ctx
        .conn
        .query_row(
            "SELECT command_redacted FROM command_runs
             WHERE workspace_id = ?1 AND status = 'failed'
             ORDER BY id DESC LIMIT 1",
            params![ws_id],
            |r| r.get(0),
        )
        .ok();
    let next_steps = match last_fail {
        Some(cmd) => format!("Resolve failing command `{cmd}` and re-verify"),
        None => "Review modified files and continue next step".to_string(),
    };

    let recent_dup: i64 = ctx
        .conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM handoffs
                WHERE workspace_id = ?1 AND authored_by = 'auto'
                  AND goal = ?2 AND status = ?3 AND created_at >= ?4
            )",
            params![ws_id, &goal, &status, ts.saturating_sub(60_000)],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if recent_dup != 0 {
        return Ok(());
    }

    save_handoff(
        &mut ctx.conn,
        ws_id,
        branch,
        "auto",
        &goal,
        &status,
        &next_steps,
        ts,
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn resolve_cursor_workspace_hint(payload: &Value) -> Option<PathBuf> {
    if let Some(roots) = payload.get("workspace_roots").and_then(|v| v.as_array()) {
        for r in roots {
            if let Some(s) = r.as_str() {
                let p = PathBuf::from(s);
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    if let Some(cwd) = payload.get("cwd").and_then(|v| v.as_str()) {
        let p = PathBuf::from(cwd);
        if p.exists() {
            return Some(p);
        }
    }
    if let Some(fp) = payload
        .get("file_path")
        .or_else(|| payload.get("path"))
        .and_then(|v| v.as_str())
    {
        for anc in Path::new(fp).ancestors() {
            if anc.is_dir() {
                return Some(anc.to_path_buf());
            }
        }
    }
    None
}

fn extract_cursor_session_id(payload: &Value) -> Option<&str> {
    payload
        .get("conversation_id")
        .or_else(|| payload.get("conversationId"))
        .or_else(|| payload.get("session_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
}

fn extract_cwd_or_root(payload: &Value, ctx: &WorkspaceCtx) -> String {
    payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| ctx.workspace_root.to_string_lossy().into_owned())
}

fn extract_exit_code(payload: &Value) -> i32 {
    if let Some(code) = payload
        .get("exit_code")
        .or_else(|| payload.get("exitCode"))
        .and_then(|v| v.as_i64())
    {
        return code as i32;
    }
    if let Some(status) = payload.get("status").and_then(|v| v.as_str()) {
        let low = status.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "failed" | "error" | "failure" | "aborted") {
            return 1;
        }
        if matches!(low.as_str(), "ok" | "success" | "passed" | "completed") {
            return 0;
        }
    }
    0
}

fn extract_shell_output(payload: &Value) -> String {
    if let Some(out) = payload.get("output").and_then(|v| v.as_str()) {
        return out.to_string();
    }
    let stdout = payload.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
    let stderr = payload.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (false, false) => format!("{stdout}\n{stderr}"),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (true, true) => String::new(),
    }
}
