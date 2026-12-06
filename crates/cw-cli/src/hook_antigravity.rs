use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cw_core::compiler::{compile_capsule, CompileOptions};
use cw_core::config::{data_dir, CliOverrides};
use cw_core::db::normalize_rel_path;
use cw_core::graph::{
    capture_file_revision, find_workspace, record_command_run, save_handoff, upsert_session,
    workspace_stats, NewCommandRun,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::common::{
    capture_dirty_delta, log_hook_error, now_ms, open_workspace_ctx_hook,
    refresh_branch_if_present, safe_rel_path, snapshot_dirty_map, WorkspaceCtx,
};

static AGY_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const REVERSE_CHUNK_BYTES: usize = 64 * 1024;
const MAX_REVERSE_SCAN_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TRANSCRIPT_LINE_BYTES: usize = 256 * 1024;
const MAX_FIRST_INPUT_SCAN_BYTES: usize = 512 * 1024;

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

    fn started_at(&self) -> i64 {
        match self {
            Self::File { started_at, .. } | Self::Command { started_at, .. } => *started_at,
        }
    }
}

pub fn run_hook(event: &str, overrides: &CliOverrides) {
    let ev = canonical_event_name(event);
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);

    let caught = panic::catch_unwind(AssertUnwindSafe(|| run_hook_inner(&ev, &raw, overrides)));
    match caught {
        Ok(Ok(Some(out_json))) => println!("{out_json}"),
        Ok(Ok(None)) => println!("{}", default_fail_open_json(&ev)),
        Ok(Err(err)) => {
            log_hook_error(None, &format!("antigravity:{ev}"), &err);
            println!("{}", default_fail_open_json(&ev));
        }
        Err(_) => {
            log_hook_error(None, &format!("antigravity:{ev}"), "hook panicked (fail-open)");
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
    let conv_id = payload
        .get("conversationId")
        .and_then(|v| v.as_str())
        .unwrap_or("default");

    let needs_rw = match event {
        "SessionStart" => false,
        "PreToolUse" => data_dir()
            .map(|d| !load_pending_calls(&d, conv_id).is_empty())
            .unwrap_or(false),
        _ => true,
    };

    let Some(mut ctx) = open_workspace_ctx_hook(ws_hint.as_deref(), overrides, !needs_rw)? else {
        return Ok(None);
    };
    let Some(ws) = find_workspace(&ctx.conn, &ctx.norm_root).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if ws.paused {
        return Ok(None);
    }

    let ts = now_ms();
    let transcript_path = payload
        .get("transcriptPath")
        .and_then(|v| v.as_str())
        .map(PathBuf::from);

    match event {
        "SessionStart" => handle_session_start(&ctx, ws.id, ts),
        "PreToolUse" => {
            if needs_rw {
                let session_id = upsert_session(
                    &mut ctx.conn,
                    ws.id,
                    Some("antigravity"),
                    Some(conv_id),
                    ws.current_branch.as_deref(),
                    ts,
                )
                .map_err(|e| e.to_string())?;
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
            }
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
                let session_id = upsert_session(
                    &mut ctx.conn,
                    ws.id,
                    Some("antigravity"),
                    Some(conv_id),
                    ws.current_branch.as_deref(),
                    ts,
                )
                .map_err(|e| e.to_string())?;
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
            let branch = refresh_branch_if_present(&mut ctx, ws.id).or(ws.current_branch);
            let session_id = upsert_session(
                &mut ctx.conn,
                ws.id,
                Some("antigravity"),
                Some(conv_id),
                branch.as_deref(),
                ts,
            )
            .map_err(|e| e.to_string())?;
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
            handle_stop(
                &mut ctx,
                ws.id,
                branch.as_deref(),
                transcript_path.as_deref(),
                &payload,
                ts,
            )?;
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

    save_single_pending_call(&ctx.data_dir, conv_id, &new_call)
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

    let needed_steps: Vec<i64> = calls
        .iter()
        .filter(|(_, c)| filter_tool_call_id.is_none_or(|id| c.tool_call_id() == id))
        .filter_map(|(_, c)| match c {
            PendingAgyCall::Command { step_idx, .. } => *step_idx,
            PendingAgyCall::File { .. } => None,
        })
        .collect();

    let transcript_results = match transcript_path {
        Some(tp) if !needed_steps.is_empty() => {
            extract_transcript_command_results_batch(tp, &needed_steps)
        }
        _ => HashMap::new(),
    };

    for (call_path, call) in calls {
        if let Some(target_id) = filter_tool_call_id {
            if call.tool_call_id() != target_id {
                continue;
            }
        }

        match call {
            PendingAgyCall::File {
                rel_path,
                prev_blob_hash,
                started_at,
                ..
            } => {
                let recorded = capture_file_revision(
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
                )
                .ok()
                .flatten();
                let age_ms = ts.saturating_sub(started_at);
                if recorded.is_some() || force || filter_tool_call_id.is_some() || age_ms >= 5_000 {
                    let _ = fs::remove_file(&call_path);
                }
            }
            PendingAgyCall::Command {
                step_idx,
                command,
                started_at,
                dirty_before,
                ..
            } => {
                let transcript_res = step_idx.and_then(|idx| transcript_results.get(&idx).cloned());
                let age_ms = ts.saturating_sub(started_at);
                if filter_tool_call_id.is_none()
                    && !force
                    && transcript_res.is_none()
                    && age_ms < 5_000
                {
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
                let _ = fs::remove_file(&call_path);
            }
        }
    }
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

    let first_input = transcript_path.and_then(extract_first_agy_user_input);
    let last_input = payload
        .get("lastUserInput")
        .and_then(|v| v.as_str())
        .map(compact_goal_line)
        .filter(|s| !s.is_empty());

    let goal = first_input
        .or(last_input)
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

/// Scans an Antigravity `transcriptPath` JSONL **backwards from EOF** in 64 KB chunks (max 2 MB),
/// skipping any oversized lines > 256 KB, returning `DONE` results for all `needed_steps` in one pass (`H4`).
fn extract_transcript_command_results_batch(
    transcript_path: &Path,
    needed_steps: &[i64],
) -> HashMap<i64, (Option<i32>, String)> {
    let mut results = HashMap::new();
    let needed: HashSet<i64> = needed_steps.iter().copied().collect();
    if needed.is_empty() {
        return results;
    }

    let Ok(mut file) = File::open(transcript_path) else {
        return results;
    };
    let Ok(meta) = file.metadata() else {
        return results;
    };

    let mut offset = meta.len();
    let mut scanned = 0u64;
    let mut carry: Vec<u8> = Vec::new();
    let mut chunk_buf = vec![0u8; REVERSE_CHUNK_BYTES];

    while offset > 0 && scanned < MAX_REVERSE_SCAN_BYTES && results.len() < needed.len() {
        let read_start = offset.saturating_sub(REVERSE_CHUNK_BYTES as u64);
        let read_len = (offset - read_start) as usize;
        if file.seek(SeekFrom::Start(read_start)).is_err() {
            break;
        }
        if file.read_exact(&mut chunk_buf[..read_len]).is_err() {
            break;
        }

        let mut window = Vec::with_capacity(read_len + carry.len());
        window.extend_from_slice(&chunk_buf[..read_len]);
        window.extend_from_slice(&carry);
        carry.clear();

        if window.len() > MAX_TRANSCRIPT_LINE_BYTES + REVERSE_CHUNK_BYTES {
            // Drop extremely huge malformed tail if a single line exceeds cap.
            if let Some(last_nl) = window.iter().rposition(|&b| b == b'\n') {
                window = window[last_nl + 1..].to_vec();
            } else {
                offset = read_start;
                scanned = scanned.saturating_add(read_len as u64);
                continue;
            }
        }

        let start_slice = if read_start > 0 {
            if let Some(first_nl) = window.iter().position(|&b| b == b'\n') {
                if first_nl <= MAX_TRANSCRIPT_LINE_BYTES {
                    carry.extend_from_slice(&window[..first_nl]);
                }
                &window[first_nl + 1..]
            } else {
                if window.len() <= MAX_TRANSCRIPT_LINE_BYTES {
                    carry = window;
                }
                offset = read_start;
                scanned = scanned.saturating_add(read_len as u64);
                continue;
            }
        } else {
            &window[..]
        };

        for raw_line in start_slice.split(|&b| b == b'\n').rev() {
            parse_transcript_line_into(raw_line, &needed, &mut results);
            if results.len() == needed.len() {
                break;
            }
        }

        offset = read_start;
        scanned = scanned.saturating_add(read_len as u64);
    }

    if offset == 0 && !carry.is_empty() && results.len() < needed.len() {
        parse_transcript_line_into(&carry, &needed, &mut results);
    }

    results
}

fn parse_transcript_line_into(
    raw_bytes: &[u8],
    needed: &HashSet<i64>,
    results: &mut HashMap<i64, (Option<i32>, String)>,
) {
    if raw_bytes.is_empty() || raw_bytes.len() > MAX_TRANSCRIPT_LINE_BYTES {
        return;
    }
    let Ok(raw) = std::str::from_utf8(raw_bytes) else {
        return;
    };
    if !raw.contains("\"step_index\"") || !raw.contains("\"DONE\"") {
        return;
    }
    let Ok(val) = serde_json::from_str::<Value>(raw.trim_end_matches('\r')) else {
        return;
    };
    let Some(idx) = val.get("step_index").and_then(|v| v.as_i64()) else {
        return;
    };
    if !needed.contains(&idx) || results.contains_key(&idx) {
        return;
    }
    if val.get("status").and_then(|v| v.as_str()) != Some("DONE") {
        return;
    }
    if let Some(content) = val.get("content").and_then(|v| v.as_str()) {
        results.insert(idx, parse_antigravity_command_content(content));
    }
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
    let mut reader = BufReader::new(file);
    let mut total_bytes = 0usize;
    let mut buf = Vec::with_capacity(4096);

    while total_bytes < MAX_FIRST_INPUT_SCAN_BYTES {
        buf.clear();
        let n = read_bounded_line(&mut reader, &mut buf, 64 * 1024)?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n);
        if n > 64 * 1024 {
            continue;
        }
        let Ok(raw) = std::str::from_utf8(&buf) else {
            continue;
        };
        if !raw.contains("\"USER_INPUT\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(raw) else {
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

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_line_bytes: usize,
) -> Option<usize> {
    let mut read_total = 0usize;
    loop {
        let avail = reader.fill_buf().ok()?;
        if avail.is_empty() {
            return Some(read_total);
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if out.len() + take <= max_line_bytes {
                out.extend_from_slice(&avail[..take]);
            }
            reader.consume(take);
            read_total = read_total.saturating_add(take);
            return Some(read_total);
        }
        let len = avail.len();
        if out.len() + len <= max_line_bytes {
            out.extend_from_slice(avail);
        }
        reader.consume(len);
        read_total = read_total.saturating_add(len);
    }
}

fn compact_goal_line(raw: &str) -> String {
    let without_tags = raw
        .replace("<USER_REQUEST>", "")
        .replace("</USER_REQUEST>", "");
    let single = without_tags.split_whitespace().collect::<Vec<_>>().join(" ");
    single.chars().take(180).collect()
}

fn extract_agy_file_path(args: &Value) -> Option<&str> {
    args.get("Path")
        .or_else(|| args.get("TargetFile"))
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("path"))
        .and_then(|v| v.as_str())
}

fn sanitize_id_part(raw: &str) -> String {
    normalize_rel_path(raw)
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

fn agy_conv_prefix(conv_id: &str) -> String {
    format!("agy_{}__", sanitize_id_part(conv_id))
}

fn agy_call_file_path(data_dir: &Path, conv_id: &str, tool_call_id: &str) -> PathBuf {
    let prefix = agy_conv_prefix(conv_id);
    let safe_tc = sanitize_id_part(tool_call_id);
    data_dir.join("state").join(format!("{prefix}{safe_tc}.json"))
}

fn load_pending_calls(data_dir: &Path, conv_id: &str) -> Vec<(PathBuf, PendingAgyCall)> {
    let state_dir = data_dir.join("state");
    let prefix = agy_conv_prefix(conv_id);
    let Ok(entries) = fs::read_dir(&state_dir) else {
        return Vec::new();
    };

    let mut calls = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(call) = serde_json::from_str::<PendingAgyCall>(&raw) {
            calls.push((path, call));
        }
    }
    calls.sort_by_key(|(_, c)| c.started_at());
    calls
}

fn save_single_pending_call(
    data_dir: &Path,
    conv_id: &str,
    call: &PendingAgyCall,
) -> Result<(), String> {
    let path = agy_call_file_path(data_dir, conv_id, call.tool_call_id());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create state dir: {e}"))?;
    }
    let json = serde_json::to_string(call).map_err(|e| e.to_string())?;
    let seq = AGY_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    fs::write(&tmp_path, json).map_err(|e| format!("write agy tmp file: {e}"))?;
    fs::rename(&tmp_path, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("rename agy state file: {e}")
    })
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
