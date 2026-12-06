use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

fn cw_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cw")
}

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src").join("lib.rs"), "pub fn ping() -> bool { true }\n").unwrap();
    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test User"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("git failed");
        assert!(st.success(), "git {:?} failed", args);
    }
}

fn run_cw_env(repo: &Path, data_dir: &Path, envs: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = Command::new(cw_bin());
    cmd.current_dir(repo).env("CW_DATA_DIR", data_dir);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.args(args).output().expect("execute cw")
}

fn mock_vector(text: &str) -> Vec<f32> {
    let low = text.to_ascii_lowercase();
    let db = if low.contains("deadlock")
        || low.contains("sqlite")
        || low.contains("lock")
        || low.contains("contention")
    {
        1.0
    } else {
        0.02
    };
    let ui = if low.contains("navbar") || low.contains("css") || low.contains("padding") {
        1.0
    } else {
        0.02
    };
    vec![db, ui, 0.02]
}

struct MockOllamaServer {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockOllamaServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ollama");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let mut expected = None;
                        while let Ok(n) = stream.read(&mut chunk) {
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            if expected.is_none() {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    let hdr = String::from_utf8_lossy(&buf[..pos]);
                                    let cl = hdr
                                        .lines()
                                        .find_map(|l| {
                                            let (k, v) = l.split_once(':')?;
                                            if k.trim().eq_ignore_ascii_case("content-length") {
                                                v.trim().parse::<usize>().ok()
                                            } else {
                                                None
                                            }
                                        })
                                        .unwrap_or(0);
                                    expected = Some(pos + 4 + cl);
                                }
                            }
                            if let Some(tot) = expected {
                                if buf.len() >= tot {
                                    break;
                                }
                            }
                        }
                        let req = String::from_utf8_lossy(&buf);
                        let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                        let parsed: Value = serde_json::from_str(body).unwrap_or_default();
                        let text = parsed["input"].as_str().unwrap_or("");
                        let vec = mock_vector(text);
                        let json = serde_json::json!({ "embeddings": [vec] }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            json.len(),
                            json
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://127.0.0.1:{port}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockOllamaServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn cli_index_and_hybrid_semantic_search_e2e_with_fail_open_and_loopback_guard() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    assert!(run_cw_env(repo.path(), data.path(), &[], &["init"]).status.success());

    // Record two distinct handoffs with disjoint vocabulary.
    assert!(
        run_cw_env(
            repo.path(),
            data.path(),
            &[],
            &[
                "handoff",
                "--goal",
                "Resolve database deadlock on write lock",
                "--status",
                "reproduced under load",
                "--next-steps",
                "serialize write transactions"
            ]
        )
        .status
        .success()
    );
    assert!(
        run_cw_env(
            repo.path(),
            data.path(),
            &[],
            &[
                "handoff",
                "--goal",
                "Fix navbar css padding spacing",
                "--status",
                "adjusted margins",
                "--next-steps",
                "verify mobile width"
            ]
        )
        .status
        .success()
    );

    // 1. Security guard: non-loopback Ollama URL must be rejected.
    let bad_url = run_cw_env(
        repo.path(),
        data.path(),
        &[],
        &["index", "--ollama-url", "http://example.com:11434"],
    );
    assert!(!bad_url.status.success(), "non-loopback Ollama URL must be rejected");
    let bad_err = String::from_utf8_lossy(&bad_url.stderr);
    assert!(bad_err.contains("non-loopback"), "unexpected error: {bad_err}");

    // 2. Index against local mock Ollama server and verify incremental skip on second run.
    let server = MockOllamaServer::start();
    let idx1 = run_cw_env(
        repo.path(),
        data.path(),
        &[],
        &["index", "--ollama-url", &server.url, "--json"],
    );
    assert!(
        idx1.status.success(),
        "cw index failed: {}",
        String::from_utf8_lossy(&idx1.stderr)
    );
    let r1: Value = serde_json::from_slice(&idx1.stdout).expect("valid index json");
    assert_eq!(r1["indexed"].as_u64(), Some(2));
    assert_eq!(r1["failed"].as_u64(), Some(0));

    let idx2 = run_cw_env(
        repo.path(),
        data.path(),
        &[],
        &["index", "--ollama-url", &server.url, "--json"],
    );
    assert!(idx2.status.success());
    let r2: Value = serde_json::from_slice(&idx2.stdout).unwrap();
    assert_eq!(r2["indexed"].as_u64(), Some(0));
    assert_eq!(r2["skipped_up_to_date"].as_u64(), Some(2));

    // 3. Semantic-only query ("sqlite contention") has ZERO lexical overlap with "database deadlock".
    let sem_out = run_cw_env(
        repo.path(),
        data.path(),
        &[("CW_OLLAMA_URL", &server.url)],
        &["search", "sqlite contention", "--semantic", "--json"],
    );
    assert!(
        sem_out.status.success(),
        "cw search --semantic failed: {}",
        String::from_utf8_lossy(&sem_out.stderr)
    );
    let sem_json: Value = serde_json::from_slice(&sem_out.stdout).expect("valid search json");
    assert_eq!(sem_json["semantic_used"].as_bool(), Some(true));
    assert!(sem_json["count"].as_u64().unwrap() >= 1);
    assert_eq!(sem_json["hits"][0]["score_source"], "semantic");
    assert!(
        sem_json["hits"][0]["preview"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("deadlock"),
        "expected deadlock hit first: {sem_json}"
    );

    // 4. Hybrid RRF match when both FTS5 and semantic match ("deadlock").
    let hyb_out = run_cw_env(
        repo.path(),
        data.path(),
        &[
            ("CW_SEMANTIC_ENABLED", "true"),
            ("CW_OLLAMA_URL", &server.url),
        ],
        &["search", "deadlock", "--json"],
    );
    assert!(hyb_out.status.success());
    let hyb_json: Value = serde_json::from_slice(&hyb_out.stdout).unwrap();
    assert_eq!(hyb_json["semantic_used"].as_bool(), Some(true));
    assert_eq!(hyb_json["hits"][0]["score_source"], "hybrid_rrf");

    // 5. --fts-only disables semantic even when CW_SEMANTIC_ENABLED=true.
    let fts_only = run_cw_env(
        repo.path(),
        data.path(),
        &[
            ("CW_SEMANTIC_ENABLED", "true"),
            ("CW_OLLAMA_URL", &server.url),
        ],
        &["search", "deadlock", "--fts-only", "--json"],
    );
    assert!(fts_only.status.success());
    let fts_json: Value = serde_json::from_slice(&fts_only.stdout).unwrap();
    assert_eq!(fts_json["semantic_used"].as_bool(), Some(false));
    assert_eq!(fts_json["hits"][0]["score_source"], "fts5");

    // 6. Fail-open when Ollama server is stopped: cw search --semantic still exits 0 via FTS5.
    let closed_url = server.url.clone();
    drop(server);
    let fallback = run_cw_env(
        repo.path(),
        data.path(),
        &[
            ("CW_OLLAMA_URL", &closed_url),
            ("CW_SEMANTIC_TIMEOUT_MS", "500"),
        ],
        &["search", "deadlock", "--semantic", "--json"],
    );
    assert!(fallback.status.success(), "semantic search must fail-open to FTS5 when Ollama is down");
    let fb_json: Value = serde_json::from_slice(&fallback.stdout).unwrap();
    assert_eq!(fb_json["semantic_used"].as_bool(), Some(false));
    assert!(fb_json["semantic_fallback_reason"].is_string());
    assert!(fb_json["count"].as_u64().unwrap() >= 1);
    assert_eq!(fb_json["hits"][0]["score_source"], "fts5");
}
