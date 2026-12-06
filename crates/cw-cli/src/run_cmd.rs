use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use cw_core::checkpoint::create_checkpoint;
use cw_core::config::CliOverrides;
use cw_core::graph::{find_workspace, record_command_run, upsert_session, NewCommandRun};
use cw_core::redactor::SecretRedactor;

use crate::common::{
    capture_dirty_delta, now_ms, open_workspace_ctx, refresh_branch_if_present, snapshot_dirty_map,
};

const HEAD_CAP: usize = 16_384;
const TAIL_CAP: usize = 16_384;

struct HeadTailCapture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
}

impl HeadTailCapture {
    fn new() -> Self {
        Self {
            head: Vec::with_capacity(HEAD_CAP),
            tail: VecDeque::with_capacity(TAIL_CAP),
            total_bytes: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        let head_rem = HEAD_CAP.saturating_sub(self.head.len());
        if head_rem > 0 {
            let take = head_rem.min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            self.push_tail(&chunk[take..]);
        } else {
            self.push_tail(chunk);
        }
    }

    fn push_tail(&mut self, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        if slice.len() >= TAIL_CAP {
            self.tail.clear();
            self.tail
                .extend(slice[slice.len() - TAIL_CAP..].iter().copied());
            return;
        }
        let needed = (self.tail.len() + slice.len()).saturating_sub(TAIL_CAP);
        for _ in 0..needed {
            let _ = self.tail.pop_front();
        }
        self.tail.extend(slice.iter().copied());
    }

    fn into_string(mut self) -> String {
        let kept = self.head.len() + self.tail.len();
        let omitted = self.total_bytes.saturating_sub(kept);
        let head_str = String::from_utf8_lossy(&self.head);
        let tail_slice = self.tail.make_contiguous();
        let tail_str = String::from_utf8_lossy(tail_slice);
        if omitted == 0 {
            format!("{head_str}{tail_str}")
        } else {
            format!("{head_str}\n... [truncated {omitted} bytes] ...\n{tail_str}")
        }
    }
}

pub fn execute_run(cmd_args: &[String], no_checkpoint: bool, overrides: &CliOverrides) -> i32 {
    if cmd_args.is_empty() {
        eprintln!("cw run: missing command after `--`");
        return 2;
    }

    let mut ctx_opt = open_workspace_ctx(None, overrides).ok();
    let ws_active = ctx_opt
        .as_ref()
        .and_then(|ctx| find_workspace(&ctx.conn, &ctx.norm_root).ok().flatten())
        .filter(|ws| !ws.paused);

    let dirty_before: HashMap<String, (i64, u64)> = match (&ctx_opt, &ws_active) {
        (Some(ctx), Some(_)) => snapshot_dirty_map(&ctx.workspace_root),
        _ => HashMap::new(),
    };

    if !no_checkpoint {
        if let (Some(ref mut ctx), Some(ws)) = (&mut ctx_opt, ws_active.as_ref()) {
            if !dirty_before.is_empty() {
                let raw_cmd = cmd_args.join(" ");
                let redacted = SecretRedactor::global().redact(&raw_cmd).text;
                let short: String = redacted.chars().take(60).collect();
                let label = format!("auto:cw-run:{short}");
                match create_checkpoint(
                    &mut ctx.conn,
                    &ctx.cas,
                    ws.id,
                    &ctx.workspace_root,
                    &label,
                    now_ms(),
                ) {
                    Ok(rep) => {
                        if rep.cap_exceeded {
                            eprintln!(
                                "cw run: warning: auto-checkpoint #{} hit safety cap (files={}, skipped={}); excess dirty files left untouched.",
                                rep.id, rep.file_count, rep.skipped_files
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("cw run: auto-checkpoint skipped: {e}");
                    }
                }
            }
        }
    }

    let started_at = now_ms();
    let mut child = match Command::new(&cmd_args[0])
        .args(&cmd_args[1..])
        .env("CARGO_TERM_COLOR", "always")
        .env("FORCE_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("cw run: failed to spawn `{}`: {err}", cmd_args[0]);
            return 127;
        }
    };

    let capture = Arc::new(Mutex::new(HeadTailCapture::new()));
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let cap_out = Arc::clone(&capture);
    let t_out = stdout_pipe.map(|pipe| thread::spawn(move || tee_stream(pipe, true, cap_out)));

    let cap_err = Arc::clone(&capture);
    let t_err = stderr_pipe.map(|pipe| thread::spawn(move || tee_stream(pipe, false, cap_err)));

    let status = child.wait();
    if let Some(h) = t_out {
        let _ = h.join();
    }
    if let Some(h) = t_err {
        let _ = h.join();
    }

    let ended_at = now_ms();
    let exit_code = match status {
        Ok(s) => s.code().unwrap_or(1),
        Err(_) => 1,
    };

    if let (Some(ref mut ctx), Some(ws)) = (&mut ctx_opt, ws_active) {
        let branch = refresh_branch_if_present(ctx, ws.id);
        let session_id = upsert_session(
            &mut ctx.conn,
            ws.id,
            Some("cw-run"),
            None,
            branch.as_deref(),
            ended_at,
        )
        .ok();
        capture_dirty_delta(ctx, ws.id, session_id, None, &dirty_before, ended_at);
        let raw_output = Arc::try_unwrap(capture)
            .map(|m| m.into_inner().map(|c| c.into_string()).unwrap_or_default())
            .unwrap_or_else(|arc| {
                arc.lock()
                    .map(|c| {
                        let kept = c.head.len() + c.tail.len();
                        let omitted = c.total_bytes.saturating_sub(kept);
                        let mut full = String::from_utf8_lossy(&c.head).into_owned();
                        if omitted > 0 {
                            full.push_str(&format!("\n... [truncated {omitted} bytes] ...\n"));
                        }
                        let tail_vec: Vec<u8> = c.tail.iter().copied().collect();
                        full.push_str(&String::from_utf8_lossy(&tail_vec));
                        full
                    })
                    .unwrap_or_default()
            });
        let cmd_str = cmd_args.join(" ");
        let _ = record_command_run(
            &mut ctx.conn,
            &NewCommandRun {
                workspace_id: ws.id,
                session_id,
                source: "cw-run",
                agent_session_id: None,
                shell_session_id: None,
                command_raw: &cmd_str,
                cwd: &ctx.workspace_root.to_string_lossy(),
                exit_code: Some(exit_code),
                started_at,
                ended_at: Some(ended_at),
                duration_ms: ended_at.saturating_sub(started_at),
                raw_output: &raw_output,
            },
        );
    }

    exit_code
}

fn tee_stream<R: Read>(mut reader: R, to_stdout: bool, capture: Arc<Mutex<HeadTailCapture>>) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let slice = &buf[..n];
                if to_stdout {
                    let mut out = io::stdout().lock();
                    let _ = out.write_all(slice);
                    let _ = out.flush();
                } else {
                    let mut err = io::stderr().lock();
                    let _ = err.write_all(slice);
                    let _ = err.flush();
                }
                if let Ok(mut guard) = capture.lock() {
                    guard.push(slice);
                }
            }
            Err(_) => break,
        }
    }
}
