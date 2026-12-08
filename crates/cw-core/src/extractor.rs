use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::git::strip_ansi;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedError {
    pub tool: String,
    pub summary: String,
    pub file_refs: Vec<String>,
}

/// Deterministically extracts core compiler/test error blocks from `raw_output`
/// without invoking an LLM (0-token).
pub fn extract_errors(command: &str, raw_output: &str) -> Vec<ExtractedError> {
    let clean = strip_ansi(raw_output);
    let lines: Vec<&str> = clean.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }

    let mut errors = Vec::new();
    let _cmd_low = command.to_ascii_lowercase();

    extract_rust_errors(&lines, &mut errors);
    extract_ts_node_errors(&lines, &mut errors);
    extract_pytest_errors(&lines, &mut errors);

    if errors.is_empty() {
        extract_generic_errors(&lines, &mut errors);
    }

    dedup_and_cap(errors, 8)
}

/// Formats extracted errors into concise multi-line text safely capped at `max_chars`.
pub fn format_extracted_errors(errors: &[ExtractedError], max_chars: usize) -> Option<String> {
    if errors.is_empty() || max_chars == 0 {
        return None;
    }
    let mut out = String::new();
    for err in errors {
        let block = if out.is_empty() {
            err.summary.clone()
        } else {
            format!("\n---\n{}", err.summary)
        };
        if out.chars().count() + block.chars().count() > max_chars {
            if out.is_empty() {
                out = truncate_chars(&err.summary, max_chars);
            }
            break;
        }
        out.push_str(&block);
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Extracts normalized file paths (`\` -> `/`, no leading `./`) mentioned in diagnostics.
pub fn extract_mentioned_paths(text: &str) -> Vec<String> {
    static ARROW_RE: OnceLock<Regex> = OnceLock::new();
    static PAREN_RE: OnceLock<Regex> = OnceLock::new();
    static PY_RE: OnceLock<Regex> = OnceLock::new();
    static COLON_RE: OnceLock<Regex> = OnceLock::new();
    static FAIL_LINE_RE: OnceLock<Regex> = OnceLock::new();

    // Jest/vitest `FAIL <file>` and pytest `FAILED <file>::<test>` name the file without a line.
    let fail_line_re = FAIL_LINE_RE.get_or_init(|| {
        Regex::new(r"(?m)^[ \t]*FAIL(?:ED)?[ \t]+([A-Za-z0-9_./\\\-]+\.[A-Za-z0-9]{1,8})(?:::|\s|$)")
            .expect("valid fail line regex")
    });
    let arrow_re = ARROW_RE.get_or_init(|| {
        Regex::new(r"-->\s*([^\s:]+):\d+:\d+").expect("valid arrow path regex")
    });
    let paren_re = PAREN_RE.get_or_init(|| {
        Regex::new(r"([A-Za-z0-9_./\\\-]+\.[A-Za-z0-9]{1,8})\(\d+,\d+\):").expect("valid ts paren regex")
    });
    let py_re = PY_RE.get_or_init(|| {
        Regex::new(r#"File "([^"]+)", line \d+"#).expect("valid python file regex")
    });
    let colon_re = COLON_RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s(])([A-Za-z0-9_./\\\-]+\.[A-Za-z0-9]{1,8}):\d+(?::\d+)?").expect("valid colon path regex")
    });

    let mut refs = Vec::new();
    for re in [fail_line_re, arrow_re, paren_re, py_re, colon_re] {
        for caps in re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                let norm = normalize_extracted_path(m.as_str());
                if !norm.is_empty() && !refs.contains(&norm) {
                    refs.push(norm);
                }
            }
        }
    }
    refs
}

fn normalize_extracted_path(raw: &str) -> String {
    let clean = raw.trim().trim_matches('"').replace('\\', "/");
    let stripped = clean.strip_prefix("./").unwrap_or(&clean);
    stripped.to_string()
}

fn extract_rust_errors(lines: &[&str], out: &mut Vec<ExtractedError>) {
    static RUST_ERR_RE: OnceLock<Regex> = OnceLock::new();
    static RUST_TEST_HDR_RE: OnceLock<Regex> = OnceLock::new();

    let err_re = RUST_ERR_RE
        .get_or_init(|| Regex::new(r"^error(?:\[E\d+\])?:\s+.+").expect("valid rustc error regex"));
    let test_hdr_re = RUST_TEST_HDR_RE
        .get_or_init(|| Regex::new(r"^----\s+(.+?)\s+stdout\s+----$").expect("valid rust test hdr"));

    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if err_re.is_match(trimmed) && !is_cargo_summary_noise(trimmed) {
            let block_end = collect_rust_diagnostic_end(lines, i);
            let block = lines[i..=block_end]
                .iter()
                .map(|l| l.trim_end())
                .collect::<Vec<_>>()
                .join("\n");
            let file_refs = extract_mentioned_paths(&block);
            if trimmed.starts_with("error[E") || !file_refs.is_empty() {
                out.push(ExtractedError {
                    tool: "rust".to_string(),
                    summary: block,
                    file_refs,
                });
                i = block_end + 1;
                continue;
            }
        } else if let Some(caps) = test_hdr_re.captures(trimmed) {
            let test_name = caps.get(1).map(|m| m.as_str()).unwrap_or("unknown");
            let mut captured = vec![format!("FAILED test: {test_name}")];
            let mut capture_next_non_empty = false;
            let mut j = i + 1;
            while j < lines.len() && captured.len() < 8 {
                let l = lines[j].trim_end();
                let lt = l.trim();
                if lt.is_empty() && captured.len() > 2 && !capture_next_non_empty {
                    break;
                }
                if lt.starts_with("---- ") || lt == "failures:" {
                    break;
                }
                if capture_next_non_empty && !lt.is_empty() {
                    captured.push(l.to_string());
                    capture_next_non_empty = false;
                } else if lt.contains("panicked at") {
                    captured.push(l.to_string());
                    capture_next_non_empty = true;
                } else if lt.contains("assertion")
                    || lt.starts_with("left:")
                    || lt.starts_with("right:")
                    || lt.starts_with("note:")
                    || captured.len() == 1
                {
                    captured.push(l.to_string());
                }
                j += 1;
            }
            let summary = captured.join("\n");
            let file_refs = extract_mentioned_paths(&summary);
            out.push(ExtractedError {
                tool: "rust-test".to_string(),
                summary,
                file_refs,
            });
            i = j;
            continue;
        }
        i += 1;
    }

    if out.is_empty() {
        for &line in lines {
            let lt = line.trim();
            if lt.starts_with("test ") && lt.ends_with("... FAILED") {
                out.push(ExtractedError {
                    tool: "rust-test".to_string(),
                    summary: lt.to_string(),
                    file_refs: Vec::new(),
                });
            }
        }
    }
}

fn collect_rust_diagnostic_end(lines: &[&str], start: usize) -> usize {
    let mut end = start;
    let mut saw_arrow = false;
    let mut context_after_arrow = 0usize;
    for (idx, line) in lines.iter().enumerate().skip(start + 1).take(10) {
        let lt = line.trim();
        if lt.starts_with("error[E") || (lt.starts_with("error:") && lt.len() > 8) {
            break;
        }
        if lt.contains("-->") {
            saw_arrow = true;
            end = idx;
            continue;
        }
        if saw_arrow {
            if lt.is_empty() {
                break;
            }
            end = idx;
            if !lt.starts_with('|') && !lt.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                break;
            }
            context_after_arrow += 1;
            if context_after_arrow >= 3 {
                break;
            }
        }
    }
    end
}

fn is_cargo_summary_noise(line: &str) -> bool {
    line.starts_with("error: could not compile")
        || line.starts_with("error: build failed")
        || line.starts_with("error: test failed")
}

fn extract_ts_node_errors(lines: &[&str], out: &mut Vec<ExtractedError>) {
    static TSC_PAREN_RE: OnceLock<Regex> = OnceLock::new();
    static TSC_COLON_RE: OnceLock<Regex> = OnceLock::new();
    static NODE_FAIL_RE: OnceLock<Regex> = OnceLock::new();

    let tsc_paren = TSC_PAREN_RE
        .get_or_init(|| Regex::new(r"^(.+?)\(\d+,\d+\):\s*error\s+TS\d+:").expect("tsc paren"));
    let tsc_colon = TSC_COLON_RE
        .get_or_init(|| Regex::new(r"^(.+?):\d+:\d+\s+-\s+error\s+TS\d+:").expect("tsc colon"));
    let fail_re = NODE_FAIL_RE.get_or_init(|| Regex::new(r"^FAIL +(.+)$").expect("jest fail"));

    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if tsc_paren.is_match(trimmed) || tsc_colon.is_match(trimmed) {
            let mut block = vec![trimmed.to_string()];
            if let Some(next) = lines.get(i + 1) {
                let nt = next.trim();
                if !nt.is_empty() && !tsc_paren.is_match(nt) && !tsc_colon.is_match(nt) {
                    block.push(nt.to_string());
                }
            }
            let summary = block.join("\n");
            let file_refs = extract_mentioned_paths(&summary);
            out.push(ExtractedError {
                tool: "typescript".to_string(),
                summary,
                file_refs,
            });
        } else if let Some(caps) = fail_re.captures(trimmed) {
            let path = caps
                .get(1)
                .map(|m| normalize_extracted_path(m.as_str()))
                .unwrap_or_default();
            let mut block = vec![trimmed.to_string()];
            for next in lines.iter().skip(i + 1).take(6) {
                let nt = next.trim();
                if nt.starts_with("FAIL ") || nt.starts_with("PASS ") {
                    break;
                }
                if nt.contains("AssertionError")
                    || nt.contains("TypeError")
                    || nt.contains("ReferenceError")
                    || nt.starts_with("Expected:")
                    || nt.starts_with("Received:")
                    || nt.starts_with("● ")
                {
                    block.push(nt.to_string());
                }
            }
            let summary = block.join("\n");
            let mut file_refs = extract_mentioned_paths(&summary);
            if !path.is_empty() && !file_refs.contains(&path) {
                file_refs.insert(0, path);
            }
            out.push(ExtractedError {
                tool: "node-test".to_string(),
                summary,
                file_refs,
            });
        } else if (trimmed.starts_with("AssertionError")
            || trimmed.starts_with("TypeError:")
            || trimmed.starts_with("ReferenceError:"))
            && out.iter().all(|e| !e.summary.contains(trimmed))
        {
            let mut block = vec![trimmed.to_string()];
            for next in lines.iter().skip(i + 1).take(3) {
                let nt = next.trim();
                if nt.starts_with("Expected:") || nt.starts_with("Received:") || nt.starts_with("at ") {
                    block.push(nt.to_string());
                }
            }
            let summary = block.join("\n");
            let file_refs = extract_mentioned_paths(&summary);
            out.push(ExtractedError {
                tool: "node".to_string(),
                summary,
                file_refs,
            });
        }
        i += 1;
    }
}

fn extract_pytest_errors(lines: &[&str], out: &mut Vec<ExtractedError>) {
    static PY_FILE_RE: OnceLock<Regex> = OnceLock::new();
    let py_file_re = PY_FILE_RE
        .get_or_init(|| Regex::new(r#"^File "([^"]+)", line \d+"#).expect("py file regex"));

    for &line in lines {
        let lt = line.trim();
        if let Some(rest) = lt.strip_prefix("FAILED ") {
            let file_part = rest.split("::").next().unwrap_or("").trim();
            let mut file_refs = Vec::new();
            if !file_part.is_empty() {
                file_refs.push(normalize_extracted_path(file_part));
            }
            out.push(ExtractedError {
                tool: "pytest".to_string(),
                summary: lt.to_string(),
                file_refs,
            });
        }
    }

    let mut i = 0;
    while i < lines.len() {
        let lt = lines[i].trim();
        if lt.starts_with("E   ") {
            let mut block = vec![lt.to_string()];
            let mut j = i + 1;
            while j < lines.len() && block.len() < 4 {
                let nt = lines[j].trim();
                if nt.starts_with("E   ") {
                    block.push(nt.to_string());
                    j += 1;
                } else {
                    break;
                }
            }
            let summary = block.join("\n");
            out.push(ExtractedError {
                tool: "pytest".to_string(),
                summary,
                file_refs: Vec::new(),
            });
            i = j;
            continue;
        }
        if lt == "Traceback (most recent call last):" {
            let mut last_frame: Option<String> = None;
            let mut exc_line: Option<String> = None;
            for next in lines.iter().skip(i + 1).take(30) {
                let nt = next.trim();
                if py_file_re.is_match(nt) {
                    last_frame = Some(nt.to_string());
                } else if !nt.is_empty()
                    && !next.starts_with(' ')
                    && !next.starts_with('\t')
                    && (nt.contains("Error:") || nt.contains("Exception:") || nt.contains("AssertionError"))
                {
                    exc_line = Some(nt.to_string());
                    break;
                }
            }
            if let Some(exc) = exc_line {
                let summary = match last_frame {
                    Some(frame) => format!("{frame}\n{exc}"),
                    None => exc,
                };
                let file_refs = extract_mentioned_paths(&summary);
                out.push(ExtractedError {
                    tool: "python".to_string(),
                    summary,
                    file_refs,
                });
            }
        }
        i += 1;
    }
}

fn extract_generic_errors(lines: &[&str], out: &mut Vec<ExtractedError>) {
    for &line in lines {
        let lt = line.trim();
        if lt.is_empty() || is_cargo_summary_noise(lt) {
            continue;
        }
        let low = lt.to_ascii_lowercase();
        let matched = lt.starts_with("FAIL\t")
            || lt.starts_with("panic:")
            || low.starts_with("error:")
            || low.starts_with("fatal:")
            || low.contains(" error:")
            || low.contains("exception:");
        if matched {
            let file_refs = extract_mentioned_paths(lt);
            out.push(ExtractedError {
                tool: "generic".to_string(),
                summary: lt.to_string(),
                file_refs,
            });
            if out.len() >= 5 {
                break;
            }
        }
    }
}

fn dedup_and_cap(errors: Vec<ExtractedError>, max_items: usize) -> Vec<ExtractedError> {
    let mut unique = Vec::new();
    for err in errors {
        if !unique.iter().any(|e: &ExtractedError| e.summary == err.summary) {
            unique.push(err);
            if unique.len() >= max_items {
                break;
            }
        }
    }
    unique
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}
