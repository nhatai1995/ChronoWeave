use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;

use crate::cas::{is_ignored_dir_path, is_sensitive_path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyKind {
    Modified,
    Added,
    Deleted,
    Untracked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDirtyEntry {
    pub rel_path: String,
    pub kind: DirtyKind,
}

/// Canonicalizes a path without Windows `\\?\` verbatim prefixes and case-folds on Windows.
pub fn normalize_path(path: &Path) -> io::Result<String> {
    let canonical = dunce::canonicalize(path)?;
    let normalized = canonical.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        Ok(normalized.to_lowercase())
    }
    #[cfg(not(windows))]
    {
        Ok(normalized)
    }
}

/// Resolves the Git repository root for `start`, supporting `git worktree` (`.git` file or dir).
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(start)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    dunce::canonicalize(Path::new(&raw)).ok()
}

/// Returns the current Git branch name or detached short commit SHA.
pub fn current_branch(repo_root: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if branch.is_empty() {
        return None;
    }
    if branch != "HEAD" {
        return Some(branch);
    }
    let sha_out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    if !sha_out.status.success() {
        return Some("HEAD".to_string());
    }
    let sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_string();
    if sha.is_empty() {
        Some("HEAD".to_string())
    } else {
        Some(format!("detached@{sha}"))
    }
}

/// Reads optional `.cwignore` patterns from `repo_root`.
pub fn read_cwignore(repo_root: &Path) -> Vec<String> {
    let path = repo_root.join(".cwignore");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| normalize_cwignore_pattern(line))
        .collect()
}

fn normalize_cwignore_pattern(pat: &str) -> String {
    let forward = pat.replace('\\', "/");
    let trimmed = forward.strip_prefix("./").unwrap_or(&forward);
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

/// Returns `true` if `rel_path` matches any `.cwignore` pattern (dir prefix, suffix glob `*.ext`, or exact path).
pub fn is_cwignored(rel_path: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let norm = normalize_cwignore_pattern(rel_path);
    for pat in patterns {
        if let Some(dir_prefix) = pat.strip_suffix('/') {
            if norm == dir_prefix || norm.starts_with(&format!("{dir_prefix}/")) {
                return true;
            }
        } else if let Some(ext) = pat.strip_prefix("*.") {
            if norm.ends_with(&format!(".{ext}")) {
                return true;
            }
        } else if let Some(suffix) = pat.strip_prefix('*') {
            if norm.ends_with(suffix) {
                return true;
            }
        } else if norm == *pat || norm.starts_with(&format!("{pat}/")) {
            return true;
        }
    }
    false
}

/// Lists dirty working-tree files using `git status --porcelain=v2 -z`, filtered by security/ignore rules.
pub fn git_dirty_files(repo_root: &Path) -> io::Result<Vec<GitDirtyEntry>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["status", "--porcelain=v2", "-z", "--untracked-files=normal"])
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git status --porcelain=v2 failed: {}",
            stderr.trim()
        )));
    }

    let cwignore = read_cwignore(repo_root);
    let mut entries = Vec::new();
    let mut parts = output.stdout.split(|&b| b == 0);
    while let Some(raw_rec) = parts.next() {
        if raw_rec.is_empty() {
            continue;
        }
        let rec = String::from_utf8_lossy(raw_rec);
        let Some((kind, rel_path)) = parse_porcelain_v2_record(&rec, &mut parts) else {
            continue;
        };
        if is_sensitive_path(&rel_path)
            || is_ignored_dir_path(&rel_path)
            || is_cwignored(&rel_path, &cwignore)
        {
            continue;
        }
        entries.push(GitDirtyEntry { rel_path, kind });
    }
    Ok(entries)
}

fn parse_porcelain_v2_record<'a>(
    rec: &str,
    parts: &mut impl Iterator<Item = &'a [u8]>,
) -> Option<(DirtyKind, String)> {
    if let Some(rest) = rec.strip_prefix("1 ") {
        let mut fields = rest.splitn(8, ' ');
        let xy = fields.next()?;
        let path = fields.nth(6)?;
        return Some((classify_xy(xy), path.replace('\\', "/")));
    }
    if let Some(rest) = rec.strip_prefix("2 ") {
        let mut fields = rest.splitn(9, ' ');
        let xy = fields.next()?;
        let new_path = fields.nth(7)?;
        let _orig_path = parts.next();
        return Some((classify_xy(xy), new_path.replace('\\', "/")));
    }
    if let Some(rest) = rec.strip_prefix("u ") {
        let mut fields = rest.splitn(10, ' ');
        let xy = fields.next()?;
        let path = fields.nth(8)?;
        return Some((classify_xy(xy), path.replace('\\', "/")));
    }
    if let Some(path) = rec.strip_prefix("? ") {
        return Some((DirtyKind::Untracked, path.replace('\\', "/")));
    }
    None
}

fn classify_xy(xy: &str) -> DirtyKind {
    let bytes = xy.as_bytes();
    let x = bytes.first().copied().unwrap_or(b'.');
    let y = bytes.get(1).copied().unwrap_or(b'.');
    if x == b'D' || y == b'D' {
        DirtyKind::Deleted
    } else if x == b'A' || y == b'A' {
        DirtyKind::Added
    } else {
        DirtyKind::Modified
    }
}

/// Reads the `HEAD` blob of `rel_path` with Git working-tree filters applied
/// (e.g. `core.autocrlf`), returning `Ok(None)` if the path does not exist at `HEAD`.
pub fn read_head_baseline_filtered(
    repo_root: &Path,
    rel_path: &str,
) -> io::Result<Option<Vec<u8>>> {
    let git_rel = rel_path.replace('\\', "/");
    let spec = format!("HEAD:{git_rel}");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--filters", &spec])
        .output()?;

    if output.status.success() {
        return Ok(Some(output.stdout));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let missing_in_head = stderr.contains("does not exist in 'HEAD'")
        || stderr.contains("exists on disk, but not in 'HEAD'")
        || stderr.contains("Not a valid object name HEAD")
        || stderr.contains("Not a valid object name")
        || stderr.contains("bad file");

    if missing_in_head {
        Ok(None)
    } else {
        Err(io::Error::other(format!(
            "git cat-file --filters failed: {}",
            stderr.trim()
        )))
    }
}

/// Strips ANSI CSI and OSC escape sequences from terminal output.
pub fn strip_ansi(input: &str) -> String {
    static ANSI_RE: OnceLock<Regex> = OnceLock::new();
    let re = ANSI_RE.get_or_init(|| {
        Regex::new(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
            .expect("valid ANSI regex")
    });
    re.replace_all(input, "").into_owned()
}

/// Truncates `raw` safely on UTF-8 char boundaries, keeping up to `head_bytes` + `tail_bytes`.
pub fn head_tail_excerpt(raw: &str, head_bytes: usize, tail_bytes: usize) -> String {
    if raw.len() <= head_bytes.saturating_add(tail_bytes) {
        return raw.to_string();
    }
    let mut head_end = head_bytes.min(raw.len());
    while head_end > 0 && !raw.is_char_boundary(head_end) {
        head_end -= 1;
    }

    let mut tail_start = raw.len().saturating_sub(tail_bytes);
    if tail_start < head_end {
        tail_start = head_end;
    }
    while tail_start < raw.len() && !raw.is_char_boundary(tail_start) {
        tail_start += 1;
    }

    if tail_start <= head_end {
        return raw.to_string();
    }

    let omitted = tail_start - head_end;
    let mut out = String::with_capacity(head_end + (raw.len() - tail_start) + 48);
    out.push_str(&raw[..head_end]);
    out.push_str(&format!("\n... [truncated {omitted} bytes] ...\n"));
    out.push_str(&raw[tail_start..]);
    out
}
