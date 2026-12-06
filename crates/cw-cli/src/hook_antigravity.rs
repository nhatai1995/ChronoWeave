use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use cw_core::compiler::{compile_capsule, CompileOptions};
use cw_core::config::CliOverrides;
use cw_core::db::normalize_rel_path;
use cw_core::graph::{
    capture_file_revision, find_workspace, record_command_run, save_handoff, upsert_session,
    workspace_stats, NewCommandRun,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::common::{
    capture_dirty_delta, log_hook_error, now_ms, open_workspace_ctx, refresh_branch_if_present,
    safe_rel_path, snapshot_dirty_map, WorkspaceCtx,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PendingAgyCall {
    File {
        tool_call_id: String,
        step_idx: Option<i64>,
        rel_path: String,
        prev_blob_hash: Option<String>,
        started_at: i64,
    },
    Command {
        tool_call_id: String,
        step_idx: Option<i64>,
        command: String,
        started_at: i64,
        dirty_before: HashMap<String, (i64, u64)>,
    },
}

impl PendingAgyCall {
    fn tool_call_id(&self) -> &str {
        match self {
            Self::File { tool_call_id, .. } | Self::Command { tool_call_id, .. } => tool_call_id,
        }
    }
}

pub fn run_hook(event: &str, overrides: &CliOverrides) {
    let ev = canonical_event_name(event);
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);

    match run_hook_inner(&ev, &raw, overrides) {
        Ok(Some(out_json)) => println!("{out_json}"),
        Ok(None) => println!("{}", default_fail_open_json(&ev)),
        Err(err) => {
            log_hook_error(None, &format!("antigravity:{ev}"), &err);
            println!("{}", default_fail_open_json(&ev));
        }
    }
}

fn default_fail_open_json(event: &str) -> &'static str {
    if event == "PreToolUse" {
        r#"{"decision":"allow"}"#
    } else {
        "{}"
    }
}

fn canonical_event_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "sessionstart" => "SessionStart".to_string(),
        "pretooluse" => "PreToolUse".to_string(),
        "posttooluse" => "PostToolUse".to_string(),
        "stop" => "Stop".to_string(),
        _ => raw.to_string(),
    }
}

fn run_hook_inner(
    event: &str,
    raw_stdin: &str,
    overrides: &CliOverrides,
) -> Result<Option<String>, String> {
    let payload: Value = if raw_stdin.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(raw_stdin).map_err(|e| format!("invalid json stdin: {e}"))?
    };

    let ws_hint = resolve_antigravity_workspace_hint(&payload);
    let mut ctx = open_workspace_ctx(ws_hint.as_deref(), overrides)?;
    let Some(ws) = find_workspace(&ctx.conn, &ctx.norm_root).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if ws.paused {
        return Ok(None);
    }

    let ts = now_ms();
    let branch = refresh_branch_if_present(&mut ctx, ws.id);
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    let transcript_path = payload
        .get("transcriptPath")
        .and_then(|v| v.as_str())
        .map(PathBuf::from);

    let session_id = upsert_session(
        &mut ctx.conn,
        ws.id,
        Some("antigravity"),
        Some(conv_id),
        branch.as_deref(),
        ts,
    )
    .map_err(|e| e.to_string())?;

    match event {
        "SessionStart" => handle_session_start(&ctx, ws.id, ts),
        "PreToolUse" => {
            flush_pending_calls(
                &mut ctx,
                ws.id,
                session_id,
                conv_id,
                transcript_path.as_deref(),
                None,
                None,
                false,
                ts,
            );
            handle_pre_tool_use(&ctx, conv_id, &payload, ts)?;
            Ok(Some(r#"{"decision":"allow"}"#.to_string()))
        }
        "PostToolUse" => {
            let tool_call_id = payload
                .get("toolCall")
                .and_then(|tc| tc.get("id"))
                .and_then(|v| v.as_str());
            let post_err = payload.get("error").and_then(|v| v.as_str());
            if let Some(tc_id) = tool_call_id {
                flush_pending_calls(
                    &mut ctx,
                    ws.id,
                    session_id,
                    conv_id,
                    transcript_path.as_deref(),
                    Some(tc_id),
                    post_err,
                    true,
                    ts,
                );
            }
            Ok(Some("{}".to_string()))
        }
        "Stop" => {
            flush_pending_calls(
                &mut ctx,
                ws.id,
                session_id,
                conv_id,
                transcript_path.as_deref(),
                None,
                payload.get("error").and_then(|v| v.as_str()),
                true,
                ts,
            );
            handle_stop(&mut ctx, ws.id, branch.as_deref(), transcript_path.as_deref(), &payload, ts)?;
            Ok(Some("{}".to_string()))
        }
        _ => Ok(None),
    }
}

fn resolve_antigravity_workspace_hint(payload: &Value) -> Option<PathBuf> {
    if let Some(cwd) = payload.get("cwd").and_then(|v| v.as_str()) {
        let p = PathBuf::from(cwd);
        if p.exists() {
            return Some(p);
        }
    }
    if let Some(arr) = payload.get("workspacePaths").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let p = PathBuf::from(s);
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn handle_session_start(
    ctx: &WorkspaceCtx,
    ws_id: i64,
    ts: i64,
) -> Result<Option<String>, String> {
    let stats = workspace_stats(&ctx.conn, ws_id).map_err(|e| e.to_string())?;
    if !stats.has_meaningful_state {
        return Ok(None);
    }

    let has_reverted: i64 = ctx
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM file_revisions WHERE workspace_id = ?1 AND reverted_by_rev_id IS NOT NULL)",
            params![ws_id],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let budget = if stats.unresolved_failures > 0 || has_reverted != 0 {
        ctx.cfg.default_capsule_tokens
    } else {
        ctx.cfg.default_capsule_tokens.min(900)
    };

    let capsule = compile_capsule(
        &ctx.conn,
        &ctx.cas,
        ws_id,
        &CompileOptions {
            max_tokens: budget,
            now_ms: ts,
            nonce: None,
            include_diffs: true,
        },
    )
    .map_err(|e| e.to_string())?;

    if capsule.trim().is_empty() {
        return Ok(None);
    }

    let out = json!({
        "injectSteps": [{
            "systemMessage": {
                "systemMessage": capsule
            }
        }]
    });
    Ok(Some(out.to_string()))
}

fn handle_pre_tool_use(
    ctx: &WorkspaceCtx,
    conv_id: &str,
    payload: &Value,
    ts: i64,
) -> Result<(), String> {
    prune_old_state_files(&ctx.data_dir.join("state"), ts);

    let Some(tool_call) = payload.get("toolCall") else {
        return Ok(());
    };
    let tool_call_id = tool_call
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let tool_name = tool_call.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = tool_call.get("args").unwrap_or(&Value::Null);
    let step_idx = payload.get("stepIdx").and_then(|v| v.as_i64());

    let new_call = match tool_name {
        "edit_file" | "write_file" | "replace_file_content" | "multi_replace_file_content" => {
            let Some(raw_path) = extract_agy_file_path(args) else {
                return Ok(());
            };
            let Some(rel_path) = safe_rel_path(&ctx.workspace_root, raw_path) else {
                return Ok(());
            };
            let prev_blob_hash = match fs::read(ctx.workspace_root.join(&rel_path)) {
                Ok(bytes) => ctx.cas.put_bytes(&rel_path, &bytes).ok().flatten(),
                Err(_) => None,
            };
            PendingAgyCall::File {
                tool_call_id,
                step_idx,
                rel_path,
                prev_blob_hash,
                started_at: ts,
            }
        }
        "run_command" => {
            let command = args
                .get("CommandLine")
                .or_else(|| args.get("command"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let dirty_before = snapshot_dirty_map(&ctx.workspace_root);
            PendingAgyCall::Command {
                tool_call_id,
                step_idx,
                command,
                started_at: ts,
                dirty_before,
            }
        }
        _ => return Ok(()),
    };

    let mut calls = load_pending_calls(&ctx.data_dir, conv_id);
    calls.retain(|c| c.tool_call_id() != new_call.tool_call_id());
    calls.push(new_call);
    save_pending_calls(&ctx.data_dir, conv_id, &calls)
}

#[allow(clippy::too_many_arguments)]
fn flush_pending_calls(
    ctx: &mut WorkspaceCtx,
    ws_id: i64,
    session_id: i64,
    conv_id: &str,
    transcript_path: Option<&Path>,
    filter_tool_call_id: Option<&str>,
    post_error: Option<&str>,
    force: bool,
    ts: i64,
) {
    let calls = load_pending_calls(&ctx.data_dir, conv_id);
    if calls.is_empty() {
        return;
    }

    let mut remaining = Vec::new();
    for call in calls {
        if let Some(target_id) = filter_tool_call_id {
            if call.tool_call_id() != target_id {
                remaining.push(call);
                continue;
            }
        }

        match call {
            PendingAgyCall::File {
                rel_path,
                prev_blob_hash,
                ..
            } => {
                let _ = capture_file_revision(
                    &mut ctx.conn,
                    &ctx.cas,
                    ws_id,
                    &ctx.workspace_root,
                    Some(session_id),
                    "antigravity",
                    Some(conv_id),
                    &rel_path,
                    prev_blob_hash,
                    ts,
                );
            }
            PendingAgyCall::Command {
                tool_call_id,
                step_idx,
                command,
                started_at,
                dirty_before,
            } => {
                let transcript_res = transcript_path
                    .zip(step_idx)
                    .and_then(|(tp, idx)| extract_transcript_command_result(tp, idx));

                let age_ms = ts.saturating_sub(started_at);
                if filter_tool_call_id.is_none() && !force && transcript_res.is_none() && age_ms < 5_000 {
                    remaining.push(PendingAgyCall::Command {
                        tool_call_id,
                        step_idx,
                        command,
                        started_at,
                        dirty_before,
                    });
                    continue;
                }

                let (exit_code, raw_output) = match transcript_res {
                    Some((code, out)) => (code, out),
                    None => (parse_post_error_exit_code(post_error), String::new()),
                };

                capture_dirty_delta(
                    ctx,
                    ws_id,
                    Some(session_id),
                    Some(conv_id),
                    &dirty_before,
                    ts,
                );

                let _ = record_command_run(
                    &mut ctx.conn,
                    &NewCommandRun {
                        workspace_id: ws_id,
                        session_id: Some(session_id),
                        source: "antigravity",
                        agent_session_id: Some(conv_id),
                        shell_session_id: None,
                        command_raw: &command,
                        cwd: &ctx.workspace_root.to_string_lossy(),
                        exit_code,
                        started_at,
                        ended_at: Some(ts),
                        duration_ms: ts.saturating_sub(started_at),
                        raw_output: &raw_output,
                    },
                );
            }
        }
    }

    let _ = save_pending_calls(&ctx.data_dir, conv_id, &remaining);
}

fn handle_stop(
    ctx: &mut WorkspaceCtx,
    ws_id: i64,
    branch: Option<&str>,
    transcript_path: Option<&Path>,
    payload: &Value,
    ts: i64,
) -> Result<(), String> {
    if payload
        .get("continuationActive")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return Ok(());
    }

    let stats = workspace_stats(&ctx.conn, ws_id).map_err(|e| e.to_string())?;
    if !stats.has_meaningful_state {
        return Ok(());
    }

    let last_input = payload
        .get("lastUserInput")
        .and_then(|v| v.as_str())
        .map(compact_goal_line)
        .filter(|s| !s.is_empty());

    let goal = last_input
        .or_else(|| transcript_path.and_then(extract_first_agy_user_input))
        .unwrap_or_else(|| "Continue active workspace task".to_string());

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
        None => "Review active changes and continue next implementation step".to_string(),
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

/// Scans an Antigravity `transcriptPath` JSONL for a `DONE` step matching `step_idx` and parses
/// its exit code and command output.
fn extract_transcript_command_result(
    transcript_path: &Path,
    step_idx: i64,
) -> Option<(Option<i32>, String)> {
    let file = File::open(transcript_path).ok()?;
    let reader = BufReader::new(file);
    let mut matched_content: Option<String> = None;

    for line in reader.lines() {
        let Ok(raw) = line else {
            continue;
        };
        if !raw.contains(&step_idx.to_string()) {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let is_step = val.get("step_index").and_then(|v| v.as_i64()) == Some(step_idx);
        let is_done = val.get("status").and_then(|v| v.as_str()) == Some("DONE");
        if is_step && is_done {
            if let Some(content) = val.get("content").and_then(|v| v.as_str()) {
                matched_content = Some(content.to_string());
            }
        }
    }

    let content = matched_content?;
    Some(parse_antigravity_command_content(&content))
}

fn parse_antigravity_command_content(content: &str) -> (Option<i32>, String) {
    let mut exit_code: Option<i32> = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command exited with code ") {
            let num_part = rest.trim_end_matches('.').trim();
            if let Ok(code) = num_part.parse::<i32>() {
                exit_code = Some(code);
                break;
            }
        }
    }

    let output = if let Some((_, after)) = content.split_once("Command output:\n") {
        after.to_string()
    } else if let Some((_, after)) = content.split_once("Command output:\r\n") {
        after.to_string()
    } else if content.contains("No output from the command.") {
        String::new()
    } else {
        content.to_string()
    };

    if exit_code.is_none() {
        exit_code = Some(0);
    }
    (exit_code, output)
}

fn parse_post_error_exit_code(post_error: Option<&str>) -> Option<i32> {
    let err = post_error?.trim();
    if err.is_empty() {
        return Some(0);
    }
    for prefix in ["exit status ", "exit code ", "Exit code "] {
        if let Some(rest) = err.strip_prefix(prefix) {
            if let Some(tok) = rest.split_whitespace().next() {
                if let Ok(code) = tok.trim_end_matches('.').parse::<i32>() {
                    return Some(code);
                }
            }
        }
    }
    Some(1)
}

fn extract_first_agy_user_input(transcript_path: &Path) -> Option<String> {
    let file = File::open(transcript_path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(100) {
        let Ok(raw) = line else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if val.get("type").and_then(|v| v.as_str()) != Some("USER_INPUT") {
            continue;
        }
        if let Some(content) = val.get("content").and_then(|v| v.as_str()) {
            let cleaned = compact_goal_line(content);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

fn compact_goal_line(raw: &str) -> String {
    let single = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    single.chars().take(180).collect()
}

fn extract_agy_file_path(args: &Value) -> Option<&str> {
    args.get("Path")
        .or_else(|| args.get("TargetFile"))
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("path"))
        .and_then(|v| v.as_str())
}

fn agy_state_path(data_dir: &Path, conv_id: &str) -> PathBuf {
    let safe_id: String = normalize_rel_path(conv_id)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    data_dir.join("state").join(format!("agy_{safe_id}.json"))
}

fn load_pending_calls(data_dir: &Path, conv_id: &str) -> Vec<PendingAgyCall> {
    let path = agy_state_path(data_dir, conv_id);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_pending_calls(
    data_dir: &Path,
    conv_id: &str,
    calls: &[PendingAgyCall],
) -> Result<(), String> {
    let path = agy_state_path(data_dir, conv_id);
    if calls.is_empty() {
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create state dir: {e}"))?;
    }
    let json = serde_json::to_string(calls).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| format!("write agy state file: {e}"))
}

fn prune_old_state_files(state_dir: &Path, now: i64) {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    let Some(cutoff) = std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_millis(now.saturating_sub(3_600_000) as u64))
    else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if let Ok(modified) = meta.modified() {
            if modified < cutoff {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}
