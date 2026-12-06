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
use serde_json::Value;

use crate::common::{
    capture_dirty_delta, log_hook_error, now_ms, open_workspace_ctx, refresh_branch_if_present,
    safe_rel_path, snapshot_dirty_map, WorkspaceCtx,
};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PreToolState {
    File {
        rel_path: String,
        prev_blob_hash: Option<String>,
        started_at: i64,
    },
    Bash {
        command: String,
        started_at: i64,
        dirty_before: HashMap<String, (i64, u64)>,
    },
}

pub fn run_hook(event: &str, overrides: &CliOverrides) {
    let ev = canonical_event_name(event);
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);

    let result = run_hook_inner(&ev, &raw, overrides);
    if let Err(err) = result {
        log_hook_error(None, &format!("claude-code:{ev}"), &err);
    }

    if ev != "SessionStart" {
        println!("{{}}");
    }
}

fn run_hook_inner(event: &str, raw_stdin: &str, overrides: &CliOverrides) -> Result<(), String> {
    let payload: Value = if raw_stdin.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(raw_stdin).map_err(|e| format!("invalid json stdin: {e}"))?
    };

    let cwd_path = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .filter(|p| p.exists());

    let mut ctx = open_workspace_ctx(cwd_path.as_deref(), overrides)?;
    let Some(ws) = find_workspace(&ctx.conn, &ctx.norm_root).map_err(|e| e.to_string())? else {
        return Ok(());
    };
    if ws.paused {
        return Ok(());
    }

    let ts = now_ms();
    let branch = refresh_branch_if_present(&mut ctx, ws.id);
    let agent_sid = payload.get("session_id").and_then(|v| v.as_str());
    let session_id = upsert_session(
        &mut ctx.conn,
        ws.id,
        Some("claude-code"),
        agent_sid,
        branch.as_deref(),
        ts,
    )
    .map_err(|e| e.to_string())?;

    match event {
        "SessionStart" => handle_session_start(&ctx, ws.id, ts),
        "PreToolUse" => handle_pre_tool_use(&ctx, &payload, ts),
        "PostToolUse" => handle_post_tool_use(&mut ctx, ws.id, session_id, agent_sid, &payload, ts),
        "PostToolUseFailure" => {
            handle_post_tool_failure(&mut ctx, ws.id, session_id, agent_sid, &payload, ts)
        }
        "PreCompact" | "Stop" | "SessionEnd" => {
            handle_auto_handoff(&mut ctx, ws.id, branch.as_deref(), &payload, ts)
        }
        _ => Ok(()),
    }
}

fn canonical_event_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "sessionstart" => "SessionStart".to_string(),
        "pretooluse" => "PreToolUse".to_string(),
        "posttooluse" => "PostToolUse".to_string(),
        "posttoolusefailure" => "PostToolUseFailure".to_string(),
        "precompact" => "PreCompact".to_string(),
        "stop" => "Stop".to_string(),
        "sessionend" => "SessionEnd".to_string(),
        _ => raw.to_string(),
    }
}

fn handle_session_start(ctx: &WorkspaceCtx, ws_id: i64, ts: i64) -> Result<(), String> {
    let stats = workspace_stats(&ctx.conn, ws_id).map_err(|e| e.to_string())?;
    if !stats.has_meaningful_state {
        return Ok(());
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

    if !capsule.trim().is_empty() {
        println!("{capsule}");
    }
    Ok(())
}

fn handle_pre_tool_use(ctx: &WorkspaceCtx, payload: &Value, ts: i64) -> Result<(), String> {
    let Some(tool_use_id) = payload.get("tool_use_id").and_then(|v| v.as_str()) else {
        return Ok(());
    };
    let tool_name = payload
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let tool_input = payload.get("tool_input").unwrap_or(&Value::Null);

    prune_old_state_files(&ctx.data_dir.join("state"), ts);

    match tool_name {
        "Edit" | "Write" | "MultiEdit" => {
            let Some(raw_file) = extract_tool_file_path(tool_input) else {
                return Ok(());
            };
            let Some(rel_path) = safe_rel_path(&ctx.workspace_root, raw_file) else {
                return Ok(());
            };
            let prev_blob_hash = match fs::read(ctx.workspace_root.join(&rel_path)) {
                Ok(bytes) => ctx.cas.put_bytes(&rel_path, &bytes).ok().flatten(),
                Err(_) => None,
            };
            save_pre_state(
                &ctx.data_dir,
                tool_use_id,
                &PreToolState::File {
                    rel_path,
                    prev_blob_hash,
                    started_at: ts,
                },
            )
        }
        "Bash" => {
            let command = tool_input
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let dirty_before = snapshot_dirty_map(&ctx.workspace_root);
            save_pre_state(
                &ctx.data_dir,
                tool_use_id,
                &PreToolState::Bash {
                    command,
                    started_at: ts,
                    dirty_before,
                },
            )
        }
        _ => Ok(()),
    }
}

fn handle_post_tool_use(
    ctx: &mut WorkspaceCtx,
    ws_id: i64,
    session_id: i64,
    agent_sid: Option<&str>,
    payload: &Value,
    ts: i64,
) -> Result<(), String> {
    let tool_name = payload
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let tool_use_id = payload.get("tool_use_id").and_then(|v| v.as_str());
    let pre_state = tool_use_id.and_then(|id| take_pre_state(&ctx.data_dir, id));

    match tool_name {
        "Edit" | "Write" | "MultiEdit" => {
            let tool_input = payload.get("tool_input").unwrap_or(&Value::Null);
            let (rel_path, prev_hash) = match pre_state {
                Some(PreToolState::File {
                    rel_path,
                    prev_blob_hash,
                    ..
                }) => (Some(rel_path), prev_blob_hash),
                _ => (
                    extract_tool_file_path(tool_input)
                        .and_then(|p| safe_rel_path(&ctx.workspace_root, p)),
                    None,
                ),
            };
            let Some(rel) = rel_path else {
                return Ok(());
            };
            capture_file_revision(
                &mut ctx.conn,
                &ctx.cas,
                ws_id,
                &ctx.workspace_root,
                Some(session_id),
                "claude-code",
                agent_sid,
                &rel,
                prev_hash,
                ts,
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        }
        "Bash" => {
            let (cmd, started_at, dirty_before) = extract_bash_pre_info(payload, pre_state, ts);
            capture_dirty_delta(ctx, ws_id, Some(session_id), agent_sid, &dirty_before, ts);
            let output = collect_tool_response_output(payload);
            let duration_ms = payload
                .get("duration_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or_else(|| ts.saturating_sub(started_at));
            record_command_run(
                &mut ctx.conn,
                &NewCommandRun {
                    workspace_id: ws_id,
                    session_id: Some(session_id),
                    source: "claude-code",
                    agent_session_id: agent_sid,
                    shell_session_id: None,
                    command_raw: &cmd,
                    cwd: &ctx.workspace_root.to_string_lossy(),
                    exit_code: Some(0),
                    started_at,
                    ended_at: Some(ts),
                    duration_ms,
                    raw_output: &output,
                },
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn handle_post_tool_failure(
    ctx: &mut WorkspaceCtx,
    ws_id: i64,
    session_id: i64,
    agent_sid: Option<&str>,
    payload: &Value,
    ts: i64,
) -> Result<(), String> {
    let tool_name = payload
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if tool_name != "Bash" {
        return Ok(());
    }
    let tool_use_id = payload.get("tool_use_id").and_then(|v| v.as_str());
    let pre_state = tool_use_id.and_then(|id| take_pre_state(&ctx.data_dir, id));

    let (cmd, started_at, dirty_before) = extract_bash_pre_info(payload, pre_state, ts);
    capture_dirty_delta(ctx, ws_id, Some(session_id), agent_sid, &dirty_before, ts);

    let err_str = payload.get("error").and_then(|v| v.as_str()).unwrap_or("");
    let (exit_code, err_body) = parse_claude_failure_error(err_str);
    let resp_out = collect_tool_response_output(payload);
    let combined_out = match (err_body.trim().is_empty(), resp_out.trim().is_empty()) {
        (false, false) => format!("{resp_out}\n{err_body}"),
        (false, true) => err_body,
        (true, false) => resp_out,
        (true, true) => String::new(),
    };

    let duration_ms = payload
        .get("duration_ms")
        .and_then(|v| v.as_i64())
        .unwrap_or_else(|| ts.saturating_sub(started_at));

    record_command_run(
        &mut ctx.conn,
        &NewCommandRun {
            workspace_id: ws_id,
            session_id: Some(session_id),
            source: "claude-code",
            agent_session_id: agent_sid,
            shell_session_id: None,
            command_raw: &cmd,
            cwd: &ctx.workspace_root.to_string_lossy(),
            exit_code: Some(exit_code),
            started_at,
            ended_at: Some(ts),
            duration_ms,
            raw_output: &combined_out,
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Parses Claude Code `PostToolUseFailure` `error` string, e.g.
/// `"Exit code 2\n\n\n(Bash returned no output)"` -> `(2, "(Bash returned no output)")`.
pub fn parse_claude_failure_error(err_str: &str) -> (i32, String) {
    let mut lines = err_str.lines();
    if let Some(first) = lines.next() {
        let trimmed = first.trim();
        if let Some(rest) = trimmed.strip_prefix("Exit code ") {
            if let Some(num_str) = rest.split_whitespace().next() {
                if let Ok(code) = num_str.parse::<i32>() {
                    let body = lines.collect::<Vec<_>>().join("\n");
                    return (code, body.trim_start_matches('\n').to_string());
                }
            }
        }
    }
    (1, err_str.to_string())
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

    let transcript_goal = payload
        .get("transcript_path")
        .and_then(|v| v.as_str())
        .and_then(|p| extract_first_user_prompt(Path::new(p)));

    let goal = transcript_goal.unwrap_or_else(|| "Continue active workspace task".to_string());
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

fn extract_first_user_prompt(transcript_path: &Path) -> Option<String> {
    let file = File::open(transcript_path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(200) {
        let Ok(raw) = line else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let is_user = val.get("type").and_then(|v| v.as_str()) == Some("user")
            || val
                .get("message")
                .and_then(|m| m.get("role"))
                .and_then(|v| v.as_str())
                == Some("user");
        if !is_user {
            continue;
        }
        let content = val
            .get("message")
            .and_then(|m| m.get("content"))
            .or_else(|| val.get("content"));
        if let Some(text) = extract_text_from_content(content?) {
            let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !single_line.is_empty() {
                return Some(single_line.chars().take(180).collect());
            }
        }
    }
    None
}

fn extract_text_from_content(content: &Value) -> Option<String> {
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = content.as_array() {
        for item in arr {
            if item.get("type").and_then(|v| v.as_str()) == Some("text") {
                if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn extract_tool_file_path(tool_input: &Value) -> Option<&str> {
    tool_input
        .get("file_path")
        .or_else(|| tool_input.get("path"))
        .and_then(|v| v.as_str())
}

fn collect_tool_response_output(payload: &Value) -> String {
    let Some(resp) = payload.get("tool_response") else {
        return String::new();
    };
    let stdout = resp.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
    let stderr = resp.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (false, false) => format!("{stdout}\n{stderr}"),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (true, true) => String::new(),
    }
}

fn extract_bash_pre_info(
    payload: &Value,
    pre_state: Option<PreToolState>,
    fallback_ts: i64,
) -> (String, i64, HashMap<String, (i64, u64)>) {
    let fallback_cmd = payload
        .get("tool_input")
        .and_then(|ti| ti.get("command"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    match pre_state {
        Some(PreToolState::Bash {
            command,
            started_at,
            dirty_before,
        }) => {
            let cmd = if command.is_empty() {
                fallback_cmd
            } else {
                command
            };
            (cmd, started_at, dirty_before)
        }
        _ => (fallback_cmd, fallback_ts, HashMap::new()),
    }
}

fn state_file_path(data_dir: &Path, tool_use_id: &str) -> PathBuf {
    let safe_id: String = normalize_rel_path(tool_use_id)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    data_dir.join("state").join(format!("pre_{safe_id}.json"))
}

fn save_pre_state(data_dir: &Path, tool_use_id: &str, state: &PreToolState) -> Result<(), String> {
    let path = state_file_path(data_dir, tool_use_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create state dir: {e}"))?;
    }
    let json = serde_json::to_string(state).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| format!("write state file: {e}"))
}

fn take_pre_state(data_dir: &Path, tool_use_id: &str) -> Option<PreToolState> {
    let path = state_file_path(data_dir, tool_use_id);
    let raw = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    serde_json::from_str(&raw).ok()
}

fn prune_old_state_files(state_dir: &Path, now: i64) {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    let one_hour_ago = std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_millis(now.saturating_sub(3_600_000) as u64));
    let Some(cutoff) = one_hour_ago else {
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
