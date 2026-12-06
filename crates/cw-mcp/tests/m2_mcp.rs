use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

use cw_core::cas::CasStore;
use cw_core::db::{init_db, open_db, record_file_revision, register_workspace, NewFileRevision};
use cw_core::git::normalize_path;
use cw_core::graph::{record_command_run, upsert_session, NewCommandRun};
use serde_json::{json, Value};
use tempfile::TempDir;

fn mcp_bin() -> &'static str {
    env!("CARGO_BIN_EXE_chronoweave-mcp")
}

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn alpha() -> i32 { 1 }\n").unwrap();

    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.email", "dev@example.com"]);
    run_git(root, &["config", "user.name", "Dev"]);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "init"]);
}

fn run_git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn send_req(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    val: Value,
) -> Value {
    let line = serde_json::to_string(&val).unwrap();
    writeln!(stdin, "{line}").unwrap();
    stdin.flush().unwrap();

    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line).unwrap();
    assert!(n > 0, "unexpected EOF waiting for JSON-RPC response");
    serde_json::from_str(&resp_line)
        .unwrap_or_else(|e| panic!("non-JSON-RPC line on stdout `{resp_line}`: {e}"))
}

#[test]
fn chronoweave_mcp_stdio_tools_resources_prompts_and_clean_stdout() {
    let data_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    init_temp_git_repo(repo_tmp.path());

    let norm_root = normalize_path(repo_tmp.path()).unwrap();
    let cas = CasStore::new(data_tmp.path().join("objects"), 2 * 1024 * 1024);
    let mut conn = open_db(&data_tmp.path().join("graph.db")).unwrap();
    init_db(&mut conn).unwrap();

    let ws_id = register_workspace(&mut conn, &norm_root, Some("main"), 1000).unwrap();
    let sess_id = upsert_session(
        &mut conn,
        ws_id,
        Some("claude-code"),
        Some("s-mcp"),
        Some("main"),
        1000,
    )
    .unwrap();

    let h0 = cas
        .put_bytes("src/lib.rs", b"pub fn alpha() -> i32 { 1 }\n")
        .unwrap()
        .unwrap();
    let h1 = cas
        .put_bytes("src/lib.rs", b"pub fn alpha() -> i32 { \"bad\" }\n")
        .unwrap()
        .unwrap();
    record_file_revision(
        &mut conn,
        &NewFileRevision {
            workspace_id: ws_id,
            session_id: Some(sess_id),
            source: "claude-code",
            agent_session_id: Some("s-mcp"),
            rel_path: "src/lib.rs",
            prev_blob_hash: Some(&h0),
            new_blob_hash: Some(&h1),
            lines_added: 1,
            lines_removed: 1,
            event_kind: "edit",
            created_at: 2000,
        },
    )
    .unwrap();

    record_command_run(
        &mut conn,
        &NewCommandRun {
            workspace_id: ws_id,
            session_id: Some(sess_id),
            source: "claude-code",
            agent_session_id: Some("s-mcp"),
            shell_session_id: None,
            command_raw: "cargo test",
            cwd: &norm_root,
            exit_code: Some(101),
            started_at: 2500,
            ended_at: Some(2700),
            duration_ms: 200,
            raw_output: "error[E0308]: mismatched types\n --> src/lib.rs:1:25\n  |\n1 | pub fn alpha() -> i32 { \"bad\" }\n  |                         ^^^^^ expected `i32`, found `&str`",
        },
    )
    .unwrap();
    // Register a second workspace to test M2 resource isolation
    let other_ws_id = register_workspace(&mut conn, "d:/other/secret-project", Some("main"), 1000).unwrap();
    drop(conn);

    let mut child = Command::new(mcp_bin())
        .env("CW_DATA_DIR", data_tmp.path())
        .arg("--workspace")
        .arg(repo_tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    // 1. initialize -> notifications/initialized (check serverInfo.name == "chronoweave-mcp")
    let init_resp = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "m2-test", "version": "0.1.0" }
            }
        }),
    );
    assert!(init_resp.get("result").is_some(), "init failed: {init_resp}");
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "chronoweave-mcp");

    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    )
    .unwrap();
    stdin.flush().unwrap();

    // 2. tools/list
    let tools_resp = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    );
    let tool_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "get_work_capsule",
        "get_recent_failures",
        "trace_file_history",
        "search_causal_memory",
        "save_session_handoff",
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing tool `{expected}` in {tool_names:?}"
        );
    }

    // 3. tools/call on all 5 tools
    let cap_call = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "get_work_capsule", "arguments": { "max_tokens": 900 } }
        }),
    );
    assert_ne!(cap_call["result"]["isError"], json!(true));
    assert!(cap_call["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("E0308"));

    let fail_call = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "get_recent_failures", "arguments": { "limit": 5 } }
        }),
    );
    assert!(fail_call["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("cargo test"));

    let trace_ok = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "trace_file_history", "arguments": { "file_path": "src/lib.rs" } }
        }),
    );
    assert_ne!(trace_ok["result"]["isError"], json!(true));
    assert!(trace_ok["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("src/lib.rs"));

    // Path traversal rejection
    let trace_bad = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "trace_file_history", "arguments": { "file_path": "../../secret.txt" } }
        }),
    );
    assert_eq!(trace_bad["result"]["isError"], json!(true));

    // Short (<3 char) + special-char search_causal_memory
    let search_short = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "search_causal_memory", "arguments": { "keyword": "sr", "since_hours": 48 } }
        }),
    );
    assert_ne!(search_short["result"]["isError"], json!(true));

    let search_special = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "search_causal_memory", "arguments": { "keyword": "* - OR \"E0308\"", "since_hours": 48 } }
        }),
    );
    assert_ne!(search_special["result"]["isError"], json!(true));

    let save_handoff_call = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "save_session_handoff",
                "arguments": {
                    "goal": "Fix alpha return value",
                    "status": "reproduced E0308",
                    "next_steps": "Return 42 instead of string literal"
                }
            }
        }),
    );
    assert_ne!(save_handoff_call["result"]["isError"], json!(true));

    // 4. resources/list & resources/read
    let res_list = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "resources/list",
            "params": {}
        }),
    );
    let uris: Vec<&str> = res_list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["uri"].as_str())
        .collect();
    assert!(uris.contains(&"chronoweave://capsule/current"));
    assert!(uris.contains(&format!("chronoweave://capsule/{ws_id}").as_str()));

    let res_read_cur = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "resources/read",
            "params": { "uri": "chronoweave://capsule/current" }
        }),
    );
    let cur_text = res_read_cur["result"]["contents"][0]["text"]
        .as_str()
        .unwrap();
    assert!(cur_text.contains("Fix alpha return value"));

    let res_read_id = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "resources/read",
            "params": { "uri": format!("chronoweave://capsule/{ws_id}") }
        }),
    );
    assert!(res_read_id["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("E0308"));

    // 5. prompts/list & prompts/get
    let prompts_list = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "prompts/list",
            "params": {}
        }),
    );
    let prompt_names: Vec<&str> = prompts_list["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(prompt_names.contains(&"resume_work"));
    assert!(prompt_names.contains(&"handoff_session"));

    let prompt_resume = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "prompts/get",
            "params": { "name": "resume_work" }
        }),
    );
    assert!(prompt_resume["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("Fix alpha return value"));

    let prompt_handoff = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "prompts/get",
            "params": { "name": "handoff_session" }
        }),
    );
    assert!(prompt_handoff["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("save_session_handoff"));

    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    let cap_tool = tools.iter().find(|t| t["name"] == "get_work_capsule").unwrap();
    assert_eq!(cap_tool["annotations"]["readOnlyHint"], json!(true));
    let handoff_tool = tools.iter().find(|t| t["name"] == "save_session_handoff").unwrap();
    assert_eq!(handoff_tool["annotations"]["readOnlyHint"], json!(false));

    // Lenient SLM deserialization: string "5" accepted for integer limit
    let fail_str_limit = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": { "name": "get_recent_failures", "arguments": { "limit": "5" } }
        }),
    );
    assert_ne!(fail_str_limit["result"]["isError"], json!(true));

    // M3: reject oversized handoff (> 500 chars goal)
    let huge_goal = "g".repeat(501);
    let oversized_handoff = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 17,
            "method": "tools/call",
            "params": {
                "name": "save_session_handoff",
                "arguments": {
                    "goal": huge_goal,
                    "status": "ok",
                    "next_steps": "next"
                }
            }
        }),
    );
    assert_eq!(oversized_handoff["result"]["isError"], json!(true));

    // M2: resources/list must NOT expose other_ws_id, and resources/read on other_ws_id must fail
    assert!(!uris.contains(&format!("chronoweave://capsule/{other_ws_id}").as_str()));
    let cross_read = send_req(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 18,
            "method": "resources/read",
            "params": { "uri": format!("chronoweave://capsule/{other_ws_id}") }
        }),
    );
    assert!(cross_read.get("error").is_some(), "cross-workspace resource read must be blocked");

    // Close stdin and verify clean exit with 0 stray stdout bytes
    drop(stdin);
    let mut leftover = String::new();
    let extra = reader.read_line(&mut leftover).unwrap();
    assert_eq!(extra, 0, "unexpected extra stdout after close: {leftover}");

    let status = child.wait().unwrap();
    assert!(status.success(), "chronoweave-mcp exited with {status}");
}
