use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;

use crate::cas::{is_ignored_dir_path, is_sensitive_path};
use crate::db::normalize_rel_path;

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

/// Resolves the Git repository root for `start` in pure Rust (zero subprocess spawn),
/// supporting both `.git` directories and `git worktree` `.git` files.
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let canon = dunce::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    for ancestor in canon.ancestors() {
        if ancestor.join(".git").exists() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// Returns the current Git branch name or detached short SHA in pure Rust (zero subprocess spawn).
pub fn current_branch(repo_root: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(repo_root)?;
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("ref: ") {
        let r = rest.trim();
        let branch = r.strip_prefix("refs/heads/").unwrap_or(r);
        if !branch.is_empty() {
            return Some(branch.to_string());
        }
        return None;
    }
    if trimmed.len() >= 7 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("detached@{}", &trimmed[..7]));
    }
    None
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let line = content.lines().next()?.trim();
        let raw_dir = line.strip_prefix("gitdir:")?.trim();
        let p = PathBuf::from(raw_dir);
        let joined = if p.is_absolute() {
            p
        } else {
            repo_root.join(p)
        };
        return dunce::canonicalize(&joined).ok().or(Some(joined));
    }
    None
}

/// Validates that `raw_path` resolves strictly inside `workspace_root` and returns a normalized
/// workspace-relative path. Rejects NUL bytes, NTFS ADS (`:`), trailing dots/spaces, symlinks,
/// NTFS reparse points/junctions, and 8.3 short-name or `..` escapes, and handles Unicode case cleanly.
pub fn resolve_safe_workspace_rel_path(workspace_root: &Path, raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim_matches(['\r', '\n']);
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }

    let canon_ws = dunce::canonicalize(workspace_root).ok()?;
    let candidate = Path::new(trimmed);

    let target = if candidate.is_absolute() {
        let mut cur_prefix_seen = false;
        for comp in candidate.components() {
            match comp {
                Component::Prefix(_) if !cur_prefix_seen => cur_prefix_seen = true,
                Component::Prefix(_) => return None,
                Component::Normal(seg) => {
                    if !is_safe_segment(&seg.to_string_lossy()) {
                        return None;
                    }
                }
                Component::RootDir | Component::CurDir | Component::ParentDir => {}
            }
        }
        candidate.to_path_buf()
    } else {
        let mut depth: i32 = 0;
        for comp in candidate.components() {
            match comp {
                Component::ParentDir => {
                    depth -= 1;
                    if depth < 0 {
                        return None;
                    }
                }
                Component::Normal(seg) => {
                    if !is_safe_segment(&seg.to_string_lossy()) {
                        return None;
                    }
                    depth += 1;
                }
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        canon_ws.join(candidate)
    };

    if has_reparse_or_symlink_in_workspace(&canon_ws, &target) {
        return None;
    }

    let resolved = resolve_canonical_existing_or_ancestor(&target)?;
    if has_reparse_or_symlink_in_workspace(&canon_ws, &resolved) {
        return None;
    }

    let rel = strip_workspace_prefix_components(&canon_ws, &resolved)?;
    if rel.split(['/', '\\']).any(|s| !is_safe_segment(s)) {
        return None;
    }

    let norm = normalize_rel_path(&rel);
    if norm.is_empty() {
        None
    } else {
        Some(norm)
    }
}

fn is_safe_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." {
        return false;
    }
    if seg.contains(':') || seg.contains('\0') {
        return false;
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return false;
    }
    true
}

fn is_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn has_reparse_or_symlink_in_workspace(canon_ws: &Path, target: &Path) -> bool {
    if is_symlink_or_reparse(target) {
        return true;
    }
    let Some(rel_parts) = strip_workspace_prefix_components_raw(canon_ws, target) else {
        return false;
    };
    let mut cur = canon_ws.to_path_buf();
    for part in rel_parts {
        cur.push(part);
        if is_symlink_or_reparse(&cur) {
            return true;
        }
    }
    false
}

fn resolve_canonical_existing_or_ancestor(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return dunce::canonicalize(path).ok();
    }
    let mut tail_rev = Vec::new();
    let mut cur = path;
    loop {
        if cur.exists() {
            let mut base = dunce::canonicalize(cur).ok()?;
            for seg in tail_rev.into_iter().rev() {
                base.push(seg);
            }
            return Some(base);
        }
        let name = cur.file_name()?;
        tail_rev.push(name.to_os_string());
        cur = cur.parent()?;
    }
}

fn strip_workspace_prefix_components_raw(
    canon_ws: &Path,
    target: &Path,
) -> Option<Vec<std::ffi::OsString>> {
    let ws_comps: Vec<Component<'_>> = canon_ws.components().collect();
    let tgt_comps: Vec<Component<'_>> = target.components().collect();
    if tgt_comps.len() <= ws_comps.len() {
        return None;
    }
    for (w, t) in ws_comps.iter().zip(tgt_comps.iter()) {
        if !components_equal(*w, *t) {
            return None;
        }
    }
    let mut rem = Vec::with_capacity(tgt_comps.len() - ws_comps.len());
    for comp in &tgt_comps[ws_comps.len()..] {
        match comp {
            Component::Normal(s) => rem.push((*s).to_os_string()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if rem.is_empty() {
        None
    } else {
        Some(rem)
    }
}

fn strip_workspace_prefix_components(canon_ws: &Path, target: &Path) -> Option<String> {
    let rem = strip_workspace_prefix_components_raw(canon_ws, target)?;
    let parts: Vec<String> = rem
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

fn components_equal(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        a.as_os_str()
            .to_string_lossy()
            .to_lowercase()
            == b.as_os_str().to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a.as_os_str() == b.as_os_str()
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
        .map(normalize_cwignore_pattern)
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

/// Lists dirty working-tree files using `git --no-optional-locks status --porcelain=v2 -z`,
/// filtered by security/ignore rules.
pub fn git_dirty_files(repo_root: &Path) -> io::Result<Vec<GitDirtyEntry>> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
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
        .arg("--no-optional-locks")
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
