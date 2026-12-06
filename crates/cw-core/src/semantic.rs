use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::Duration;

use rusqlite::{params, Connection};
use serde::Serialize;

use crate::compiler::egress_redact;
use crate::config::{validate_loopback_ollama_url, SemanticConfig};
use crate::db::with_immediate_tx;

const MAX_EMBED_TEXT_CHARS: usize = 4000;
const MAX_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_EMBED_DIM: usize = 8192;
const MAX_SCAN_EMBEDDINGS: i64 = 10_000;
const MIN_COSINE_SIMILARITY: f32 = 0.20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexReport {
    pub model: String,
    pub ollama_url: String,
    pub scanned: usize,
    pub indexed: usize,
    pub skipped_up_to_date: usize,
    pub failed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_error: Option<String>,
}

/// Resolves a validated loopback Ollama URL directly into an `IpAddr` + port (no DNS lookup).
fn resolve_loopback_addr(url: &str) -> Result<(SocketAddr, String), String> {
    let (host, port) = validate_loopback_ollama_url(url)?;
    let (ip, host_header) = if host == "::1" {
        (IpAddr::V6(Ipv6Addr::LOCALHOST), format!("[::1]:{port}"))
    } else {
        (IpAddr::V4(Ipv4Addr::LOCALHOST), format!("127.0.0.1:{port}"))
    };
    Ok((SocketAddr::new(ip, port), host_header))
}

/// Calls a local loopback Ollama server (`POST /api/embed`, with legacy `POST /api/embeddings`
/// fallback on HTTP 404) and returns a unit-normalized embedding vector.
///
/// Security: redacts `raw_text` via `egress_redact` BEFORE truncation and restricts network I/O
/// strictly to loopback addresses.
pub fn ollama_embed(cfg: &SemanticConfig, raw_text: &str) -> Result<Vec<f32>, String> {
    cfg.validate().map_err(|e| e.to_string())?;
    let (addr, host_header) = resolve_loopback_addr(&cfg.ollama_url)?;
    let timeout = Duration::from_millis(cfg.timeout_ms);

    // Always redact BEFORE truncating or transmitting even over loopback.
    let redacted = egress_redact(raw_text);
    let input: String = redacted.chars().take(MAX_EMBED_TEXT_CHARS).collect();
    if input.trim().is_empty() {
        return Err("cannot embed empty text".to_string());
    }

    let modern_body = serde_json::json!({
        "model": cfg.model,
        "input": input,
    })
    .to_string();

    let (status, resp_body) =
        http_post_loopback(addr, &host_header, "/api/embed", &modern_body, timeout)?;

    if status == 404 {
        let legacy_body = serde_json::json!({
            "model": cfg.model,
            "prompt": input,
        })
        .to_string();
        let (legacy_status, legacy_resp) =
            http_post_loopback(addr, &host_header, "/api/embeddings", &legacy_body, timeout)?;
        if !(200..300).contains(&legacy_status) {
            return Err(format!(
                "ollama /api/embeddings returned HTTP {legacy_status}: {}",
                truncate_err(&legacy_resp)
            ));
        }
        return parse_embedding_response(&legacy_resp);
    }

    if !(200..300).contains(&status) {
        return Err(format!(
            "ollama /api/embed returned HTTP {status}: {}",
            truncate_err(&resp_body)
        ));
    }

    parse_embedding_response(&resp_body)
}

fn truncate_err(body: &[u8]) -> String {
    let s = String::from_utf8_lossy(body);
    let trimmed = s.trim();
    if trimmed.chars().count() <= 160 {
        trimmed.to_string()
    } else {
        let p: String = trimmed.chars().take(157).collect();
        format!("{p}...")
    }
}

fn http_post_loopback(
    addr: SocketAddr,
    host_header: &str,
    path: &str,
    json_body: &str,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("failed connecting to Ollama at {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json_body.len(),
        json_body
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("failed writing Ollama request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("failed flushing Ollama request: {e}"))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len().saturating_add(n) > MAX_HTTP_RESPONSE_BYTES {
                    return Err(format!(
                        "Ollama response exceeded {MAX_HTTP_RESPONSE_BYTES} byte safety cap"
                    ));
                }
                raw.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("failed reading Ollama response: {e}")),
        }
    }

    parse_http_response(&raw)
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from Ollama (missing header terminator)".to_string())?;
    let header_bytes = &raw[..split];
    let body_raw = &raw[split + 4..];

    let header_str = std::str::from_utf8(header_bytes)
        .map_err(|_| "non-UTF8 HTTP response headers from Ollama".to_string())?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "empty HTTP status line from Ollama".to_string())?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("invalid HTTP status line from Ollama: `{status_line}`"))?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let lname = name.trim().to_ascii_lowercase();
            let v = val.trim();
            if lname == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if lname == "content-length" {
                content_length = v.parse::<usize>().ok();
            }
        }
    }

    let body = if is_chunked {
        decode_chunked(body_raw)?
    } else if let Some(len) = content_length {
        if body_raw.len() < len {
            return Err(format!(
                "truncated Ollama HTTP response body (expected {len} bytes, got {})",
                body_raw.len()
            ));
        }
        body_raw[..len].to_vec()
    } else {
        body_raw.to_vec()
    };

    Ok((status, body))
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let crlf = input
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "malformed chunked response (missing chunk size CRLF)".to_string())?;
        let size_line = std::str::from_utf8(&input[..crlf])
            .map_err(|_| "invalid UTF-8 in chunk size".to_string())?;
        let hex_size = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_size, 16)
            .map_err(|_| format!("invalid chunk size `{hex_size}`"))?;
        input = &input[crlf + 2..];
        if chunk_len == 0 {
            break;
        }
        if input.len() < chunk_len + 2 {
            return Err("truncated chunked response body".to_string());
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_RESPONSE_BYTES {
            return Err("chunked response exceeded safety cap".to_string());
        }
        out.extend_from_slice(&input[..chunk_len]);
        input = &input[chunk_len + 2..];
    }
    Ok(out)
}

fn parse_embedding_response(body: &[u8]) -> Result<Vec<f32>, String> {
    let val: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| format!("invalid JSON from Ollama embedding endpoint: {e}"))?;

    let arr = val
        .get("embeddings")
        .and_then(|e| e.as_array())
        .and_then(|outer| outer.first())
        .and_then(|inner| inner.as_array())
        .or_else(|| val.get("embedding").and_then(|e| e.as_array()))
        .ok_or_else(|| "Ollama response missing `embeddings` or `embedding` array".to_string())?;

    if arr.is_empty() || arr.len() > MAX_EMBED_DIM {
        return Err(format!(
            "Ollama returned unsupported embedding dimension {}",
            arr.len()
        ));
    }

    let mut vec = Vec::with_capacity(arr.len());
    for v in arr {
        let f = v
            .as_f64()
            .ok_or_else(|| "Ollama embedding element was not a number".to_string())?
            as f32;
        if !f.is_finite() {
            return Err("Ollama embedding contained non-finite float".to_string());
        }
        vec.push(f);
    }

    normalize_unit(&mut vec)?;
    Ok(vec)
}

pub fn normalize_unit(vec: &mut [f32]) -> Result<(), String> {
    let norm_sq: f64 = vec.iter().map(|&x| (x as f64) * (x as f64)).sum();
    if !norm_sq.is_finite() || norm_sq <= 1e-12 {
        return Err("Ollama embedding vector had zero norm".to_string());
    }
    let inv = (1.0 / norm_sq.sqrt()) as f32;
    for x in vec.iter_mut() {
        *x *= inv;
    }
    Ok(())
}

pub fn encode_f32_blob(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for &f in vec {
        bytes.extend_from_slice(&f.to_le_bytes());
    }
    bytes
}

pub fn dot_product_blob(query_unit: &[f32], blob: &[u8]) -> Option<f32> {
    let (chunks, rem) = blob.as_chunks::<4>();
    if !rem.is_empty() || chunks.len() != query_unit.len() {
        return None;
    }
    let mut sum = 0.0f64;
    for (q, chunk) in query_unit.iter().zip(chunks) {
        let v = f32::from_le_bytes(*chunk);
        if !v.is_finite() {
            return None;
        }
        sum += (*q as f64) * (v as f64);
    }
    Some(sum as f32)
}

/// Returns how many embeddings exist for `(workspace_id, model)`.
/// Tolerates unmigrated v1 read-only DBs by returning `0`.
pub fn count_workspace_embeddings(conn: &Connection, workspace_id: i64, model: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM memory_embeddings WHERE workspace_id = ?1 AND model = ?2",
        params![workspace_id, model],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

/// Incrementally indexes `memory_fts` entries for `workspace_id` into `memory_embeddings`
/// using the local loopback Ollama endpoint in `cfg`.
pub fn index_workspace_embeddings(
    conn: &mut Connection,
    workspace_id: i64,
    cfg: &SemanticConfig,
    limit: usize,
    force: bool,
    now_ms: i64,
) -> Result<IndexReport, String> {
    cfg.validate().map_err(|e| e.to_string())?;
    let safe_limit = limit.clamp(1, 2000) as i64;

    // Load existing content_hashes for incremental skipping.
    let mut existing: HashMap<(String, i64), String> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT entity_type, entity_id, content_hash
                 FROM memory_embeddings
                 WHERE workspace_id = ?1 AND model = ?2",
            )
            .map_err(|e| format!("prepare existing embeddings query failed: {e}"))?;
        let rows = stmt
            .query_map(params![workspace_id, &cfg.model], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| format!("query existing embeddings failed: {e}"))?;
        for row in rows {
            let (et, eid, ch) = row.map_err(|e| e.to_string())?;
            existing.insert((et, eid), ch);
        }
    }

    // Read candidate entries from `memory_fts` newest-first by rowid.
    let mut candidates: Vec<(String, i64, String)> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT entity_type, entity_id, content
                 FROM memory_fts
                 WHERE workspace_id = ?1
                 ORDER BY rowid DESC
                 LIMIT ?2",
            )
            .map_err(|e| format!("prepare memory_fts scan failed: {e}"))?;
        let rows = stmt
            .query_map(params![workspace_id, safe_limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| format!("query memory_fts scan failed: {e}"))?;
        for row in rows {
            candidates.push(row.map_err(|e| e.to_string())?);
        }
    }

    let mut report = IndexReport {
        model: cfg.model.clone(),
        ollama_url: cfg.ollama_url.clone(),
        scanned: candidates.len(),
        indexed: 0,
        skipped_up_to_date: 0,
        failed: 0,
        first_error: None,
    };

    let mut to_upsert: Vec<(String, i64, String, i64, Vec<u8>)> = Vec::new();

    for (entity_type, entity_id, raw_content) in candidates {
        let redacted = egress_redact(&raw_content);
        if redacted.trim().is_empty() {
            report.skipped_up_to_date += 1;
            continue;
        }
        let content_hash = blake3::hash(redacted.as_bytes()).to_hex().to_string();
        if !force {
            if let Some(prev_hash) = existing.get(&(entity_type.clone(), entity_id)) {
                if prev_hash == &content_hash {
                    report.skipped_up_to_date += 1;
                    continue;
                }
            }
        }

        match ollama_embed(cfg, &redacted) {
            Ok(vec) => {
                let dim = vec.len() as i64;
                let blob = encode_f32_blob(&vec);
                to_upsert.push((entity_type, entity_id, content_hash, dim, blob));
            }
            Err(e) => {
                report.failed += 1;
                if report.first_error.is_none() {
                    report.first_error = Some(e);
                }
                // Fail-fast if Ollama server is unreachable on first attempt to avoid waiting N * timeout.
                if report.indexed == 0 && report.failed >= 2 {
                    break;
                }
            }
        }
    }

    if !to_upsert.is_empty() {
        let model = cfg.model.clone();
        with_immediate_tx(conn, |tx| {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO memory_embeddings
                 (workspace_id, entity_type, entity_id, model, content_hash, dim, vector, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (et, eid, ch, dim, blob) in &to_upsert {
                stmt.execute(params![workspace_id, et, eid, &model, ch, dim, blob, now_ms])?;
            }
            Ok::<(), rusqlite::Error>(())
        })
        .map_err(|e| format!("persist embeddings failed: {e}"))?;
        report.indexed = to_upsert.len();
    }

    Ok(report)
}

/// Searches stored unit-normalized embeddings for `(workspace_id, model)` by cosine similarity.
pub fn search_semantic_embeddings(
    conn: &Connection,
    workspace_id: i64,
    model: &str,
    query_unit: &[f32],
    limit: usize,
) -> rusqlite::Result<Vec<(String, i64, f32)>> {
    let safe_limit = limit.clamp(1, 200);
    let expected_dim = query_unit.len() as i64;
    let mut stmt = match conn.prepare(
        "SELECT entity_type, entity_id, vector
         FROM memory_embeddings
         WHERE workspace_id = ?1 AND model = ?2 AND dim = ?3
         ORDER BY created_at DESC
         LIMIT ?4",
    ) {
        Ok(s) => s,
        Err(_) => return Ok(Vec::new()),
    };

    let rows = stmt.query_map(
        params![workspace_id, model, expected_dim, MAX_SCAN_EMBEDDINGS],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        },
    )?;

    let mut scored = Vec::new();
    for row in rows {
        let (et, eid, blob) = row?;
        if let Some(sim) = dot_product_blob(query_unit, &blob) {
            if sim >= MIN_COSINE_SIMILARITY {
                scored.push((et, eid, sim));
            }
        }
    }

    scored.sort_by(|a, b| {
        b.2.partial_cmp(&a.2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    scored.truncate(safe_limit);
    Ok(scored)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use tempfile::TempDir;

    use crate::config::{validate_loopback_ollama_url, SemanticConfig};
    use crate::db::{
        forget_since, init_db, open_db, register_workspace,
    };
    use crate::graph::{record_command_run, save_handoff, NewCommandRun};
    use crate::query::{query_hybrid_search_hits, HybridMode, SearchKindFilter, SearchQuery};

    use super::{
        count_workspace_embeddings, index_workspace_embeddings, ollama_embed,
    };

    fn concept_vector(text: &str) -> Vec<f32> {
        let low = text.to_ascii_lowercase();
        let db_score = if low.contains("deadlock")
            || low.contains("database")
            || low.contains("sqlite")
            || low.contains("contention")
            || low.contains("lock")
            || low.contains("hang")
        {
            1.0
        } else {
            0.05
        };
        let ui_score = if low.contains("css")
            || low.contains("button")
            || low.contains("padding")
            || low.contains("color")
            || low.contains("layout")
        {
            1.0
        } else {
            0.05
        };
        let auth_score = if low.contains("oauth") || low.contains("jwt") || low.contains("login") {
            1.0
        } else {
            0.05
        };
        vec![db_score, ui_score, auth_score]
    }

    fn spawn_mock_ollama(
        max_requests: usize,
        chunked: bool,
        legacy_only: bool,
    ) -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ollama");
        let port = listener.local_addr().unwrap().port();
        let seen_bodies = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_bodies);

        let handle = thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut expected_total = None;
                while let Ok(n) = stream.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let hdr = String::from_utf8_lossy(&req_buf[..pos]);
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
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(total) = expected_total {
                        if req_buf.len() >= total {
                            break;
                        }
                    }
                }

                let req_str = String::from_utf8_lossy(&req_buf);
                let first_line = req_str.lines().next().unwrap_or("");
                let body_str = req_str
                    .split_once("\r\n\r\n")
                    .map(|(_, b)| b.to_string())
                    .unwrap_or_default();
                seen_clone.lock().unwrap().push(body_str.clone());

                if legacy_only && first_line.starts_with("POST /api/embed ") {
                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
                    let _ = stream.write_all(resp.as_bytes());
                    continue;
                }

                let parsed: serde_json::Value =
                    serde_json::from_str(&body_str).unwrap_or_default();
                let text = parsed
                    .get("input")
                    .or_else(|| parsed.get("prompt"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let vec = concept_vector(text);

                let json = if first_line.starts_with("POST /api/embeddings ") {
                    serde_json::json!({ "embedding": vec }).to_string()
                } else {
                    serde_json::json!({ "embeddings": [vec] }).to_string()
                };

                let resp = if chunked {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                        json.len(),
                        json
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        json.len(),
                        json
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        (format!("http://127.0.0.1:{port}"), seen_bodies, handle)
    }

    #[test]
    fn loopback_url_validation_rejects_external_hosts_and_injection() {
        assert_eq!(
            validate_loopback_ollama_url("http://127.0.0.1:11434").unwrap(),
            ("127.0.0.1".to_string(), 11434)
        );
        assert_eq!(
            validate_loopback_ollama_url("http://localhost:12345/").unwrap(),
            ("127.0.0.1".to_string(), 12345)
        );
        assert_eq!(
            validate_loopback_ollama_url("http://[::1]:11434").unwrap(),
            ("::1".to_string(), 11434)
        );

        for bad in [
            "https://127.0.0.1:11434",
            "http://example.com:11434",
            "http://10.0.0.5:11434",
            "http://127.0.0.1@evil.com:11434",
            "http://127.0.0.1:11434/api/embed",
            "http://127.0.0.1:0",
            "http://[fe80::1]:11434",
            "http://localhost:11434\r\nX-Injected: 1",
        ] {
            assert!(
                validate_loopback_ollama_url(bad).is_err(),
                "expected URL `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn mock_ollama_embed_redacts_secrets_handles_chunked_and_legacy_404() {
        // Test chunked /api/embed + secret redaction BEFORE TCP transmission.
        let (url, seen, h) = spawn_mock_ollama(1, true, false);
        let cfg = SemanticConfig {
            enabled: true,
            ollama_url: url,
            model: "nomic-embed-text".to_string(),
            timeout_ms: 3000,
        };
        let vec = ollama_embed(
            &cfg,
            "database lock with secret ghp_0123456789abcdefghijklmnopqrstuvwxyz",
        )
        .expect("chunked embed failed");
        h.join().unwrap();
        assert_eq!(vec.len(), 3);
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(
            !reqs[0].contains("ghp_012345"),
            "secret leaked over loopback TCP request: {}",
            reqs[0]
        );
        assert!(reqs[0].contains("[REDACTED:github-pat]"));

        // Test 404 fallback from /api/embed to legacy /api/embeddings.
        let (legacy_url, legacy_seen, lh) = spawn_mock_ollama(2, false, true);
        let legacy_cfg = SemanticConfig {
            enabled: true,
            ollama_url: legacy_url,
            model: "nomic-embed-text".to_string(),
            timeout_ms: 3000,
        };
        let legacy_vec = ollama_embed(&legacy_cfg, "css button padding").expect("legacy embed failed");
        lh.join().unwrap();
        assert_eq!(legacy_vec.len(), 3);
        assert_eq!(legacy_seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn hybrid_rrf_finds_semantic_match_fails_open_and_purges_on_forget() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("graph.db");
        let mut conn = open_db(&db_path).unwrap();
        init_db(&mut conn).unwrap();

        let base_ts = 1_750_000_000_000i64;
        let ws_id = register_workspace(&mut conn, "/tmp/sem-repo", Some("main"), base_ts).unwrap();

        save_handoff(
            &mut conn,
            ws_id,
            Some("main"),
            "agent",
            "Fix database deadlock on write lock",
            "investigating timeout",
            "serialize transactions",
            base_ts + 1_000,
        )
        .unwrap();
        save_handoff(
            &mut conn,
            ws_id,
            Some("main"),
            "agent",
            "Adjust css button padding color",
            "styled navbar",
            "check mobile layout",
            base_ts + 2_000,
        )
        .unwrap();
        record_command_run(
            &mut conn,
            &NewCommandRun {
                workspace_id: ws_id,
                session_id: None,
                source: "bash",
                agent_session_id: None,
                shell_session_id: None,
                command_raw: "cargo test db_deadlock",
                cwd: "/tmp/sem-repo",
                exit_code: Some(101),
                started_at: base_ts + 3_000,
                ended_at: Some(base_ts + 3_500),
                duration_ms: 500,
                raw_output: "thread panicked: database deadlock detected",
            },
        )
        .unwrap();

        // 3 indexed rows + 2 semantic search queries = 5 mock requests.
        let (url, _seen, handle) = spawn_mock_ollama(5, false, false);
        let cfg = SemanticConfig {
            enabled: true,
            ollama_url: url,
            model: "nomic-embed-text".to_string(),
            timeout_ms: 3000,
        };

        let report =
            index_workspace_embeddings(&mut conn, ws_id, &cfg, 50, false, base_ts + 4_000)
                .expect("index embeddings");
        assert_eq!(report.indexed, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(count_workspace_embeddings(&conn, ws_id, &cfg.model), 3);

        // Incremental second run must skip all 3 without calling Ollama!
        let report2 =
            index_workspace_embeddings(&mut conn, ws_id, &cfg, 50, false, base_ts + 4_500)
                .expect("incremental index");
        assert_eq!(report2.indexed, 0);
        assert_eq!(report2.skipped_up_to_date, 3);

        // Query 1: ZERO lexical overlap with "database deadlock" ("sqlite contention hang").
        let sem_only = query_hybrid_search_hits(
            &conn,
            ws_id,
            &SearchQuery {
                keyword: "sqlite contention hang",
                limit: 5,
                since_hours: None,
                now_ms: base_ts + 5_000,
                kind: SearchKindFilter::All,
            },
            &cfg,
            HybridMode::Auto,
        )
        .unwrap();
        assert!(sem_only.semantic_used);
        assert!(sem_only.count >= 1, "expected semantic hit with zero lexical overlap");
        assert_eq!(sem_only.hits[0].score_source, "semantic");
        assert!(
            sem_only.hits[0].preview.to_ascii_lowercase().contains("deadlock"),
            "top semantic hit should be deadlock entry: {:?}",
            sem_only.hits
        );

        // Query 2: matches BOTH FTS5 and semantic ("deadlock") -> hybrid_rrf!
        let hybrid = query_hybrid_search_hits(
            &conn,
            ws_id,
            &SearchQuery {
                keyword: "deadlock",
                limit: 5,
                since_hours: None,
                now_ms: base_ts + 5_000,
                kind: SearchKindFilter::All,
            },
            &cfg,
            HybridMode::Auto,
        )
        .unwrap();
        assert!(hybrid.semantic_used);
        assert!(hybrid.hits.iter().any(|h| h.score_source == "hybrid_rrf"));

        handle.join().unwrap();

        // Fail-open when Ollama port is closed: falls back to FTS5 with zero error.
        let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        let down_cfg = SemanticConfig {
            enabled: true,
            ollama_url: format!("http://127.0.0.1:{closed_port}"),
            model: "nomic-embed-text".to_string(),
            timeout_ms: 500,
        };
        let fallback = query_hybrid_search_hits(
            &conn,
            ws_id,
            &SearchQuery {
                keyword: "deadlock",
                limit: 5,
                since_hours: None,
                now_ms: base_ts + 5_000,
                kind: SearchKindFilter::All,
            },
            &down_cfg,
            HybridMode::Auto,
        )
        .unwrap();
        assert!(!fallback.semantic_used);
        assert!(fallback.semantic_fallback_reason.is_some());
        assert!(fallback.count >= 1);
        assert_eq!(fallback.hits[0].score_source, "fts5");

        // Forget must purge embeddings too (no ghost vectors).
        forget_since(&mut conn, None, ws_id, base_ts).unwrap();
        assert_eq!(count_workspace_embeddings(&conn, ws_id, &cfg.model), 0);
    }
}
