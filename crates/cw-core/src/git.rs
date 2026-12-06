use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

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

/// Resolves the `.git` directory for `repo_root`, supporting `.git` worktree pointer files.
pub fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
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

/// Returns `true` when `repo_root` currently has an active rebase in progress.
pub fn is_git_rebase_in_progress(repo_root: &Path) -> bool {
    let Some(git_dir) = resolve_git_dir(repo_root) else {
        return false;
    };
    git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists()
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
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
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

const MAX_GITIGNORE_RULES: usize = 2048;
const MAX_GITIGNORE_RULE_LEN: usize = 512;

/// Reads raw non-empty, non-comment pattern lines from `<workspace_root>/.gitignore`
/// and `<git_dir>/info/exclude` (bounded to avoid pathological rule sets).
pub fn read_gitignore_rules(workspace_root: &Path) -> Vec<String> {
    let mut rules = Vec::new();
    let mut collect_from = |path: &Path| {
        let Ok(raw) = fs::read_to_string(path) else {
            return;
        };
        for line in raw.lines() {
            if rules.len() >= MAX_GITIGNORE_RULES {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']).trim();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed.len() > MAX_GITIGNORE_RULE_LEN
            {
                continue;
            }
            rules.push(trimmed.to_string());
        }
    };

    if let Some(git_dir) = resolve_git_dir(workspace_root) {
        collect_from(&git_dir.join("info").join("exclude"));
    }
    collect_from(&workspace_root.join(".gitignore"));
    rules
}

/// Evaluates `.gitignore` / `.git/info/exclude` rules (last-match-wins, `!` negation,
/// trailing `/`, leading `/`, `*`/`?`/`**`), enforcing Git's directory-prefix exclusion rule:
/// if an ancestor directory is excluded (including by un-slashed rules like `gencode`), files
/// beneath it stay ignored and cannot be re-included by later `!` rules.
pub fn is_gitignored(rel_path: &str, rules: &[String]) -> bool {
    if rules.is_empty() {
        return false;
    }
    let clean = normalize_gitignore_subject(rel_path);
    if clean.is_empty() {
        return false;
    }

    let segs: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return false;
    }

    // Check every ancestor directory prefix first (with `is_dir = true`).
    let mut prefix = String::with_capacity(clean.len());
    for (idx, seg) in segs.iter().enumerate() {
        if idx > 0 {
            prefix.push('/');
        }
        prefix.push_str(seg);
        let is_dir = idx + 1 < segs.len();
        if is_dir && eval_gitignore_rules(&prefix, rules, true) {
            return true;
        }
    }

    eval_gitignore_rules(&clean, rules, false)
}

fn eval_gitignore_rules(subject: &str, rules: &[String], is_dir: bool) -> bool {
    let mut ignored = false;
    for raw in rules {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (negated, pat_raw) = if let Some(rest) = trimmed.strip_prefix('!') {
            (true, rest)
        } else {
            (false, trimmed)
        };
        if matches_gitignore_pattern(subject, pat_raw, is_dir) {
            ignored = !negated;
        }
    }
    ignored
}

fn normalize_gitignore_subject(raw: &str) -> String {
    let forward = raw.replace('\\', "/");
    let stripped = forward.strip_prefix("./").unwrap_or(&forward).trim_start_matches('/');
    #[cfg(windows)]
    {
        stripped.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped.to_string()
    }
}

fn matches_gitignore_pattern(subject: &str, raw_pat: &str, is_dir: bool) -> bool {
    let pat_fwd = raw_pat.replace('\\', "/");
    let dir_only = pat_fwd.ends_with('/');
    if dir_only && !is_dir {
        return false;
    }
    let mut pat = pat_fwd.trim_end_matches('/').to_string();
    let anchored = pat.starts_with('/');
    if anchored {
        pat = pat.trim_start_matches('/').to_string();
    }
    if pat.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        pat = pat.to_lowercase();
    }

    // R4: `dir/**` must not exclude `dir` itself when matching an ancestor prefix (`is_dir == true`),
    // so `!dir/keep.txt` can still re-include children while `dir/**` catches descendants.
    if is_dir {
        if let Some(base_prefix) = pat.strip_suffix("/**") {
            let matches_prefix_itself = if anchored || base_prefix.contains('/') {
                glob_match_path(base_prefix, subject)
            } else {
                glob_match_segment(base_prefix, subject.rsplit('/').next().unwrap_or(subject))
            };
            if matches_prefix_itself {
                return false;
            }
        }
    }

    if anchored || pat.contains('/') {
        glob_match_path(&pat, subject)
    } else {
        let base = subject.rsplit('/').next().unwrap_or(subject);
        glob_match_segment(&pat, base)
    }
}

fn glob_match_segment(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut match_ti) = (None::<usize>, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn glob_match_path(pat: &str, path: &str) -> bool {
    let p_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    let t_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut match_ti) = (None::<usize>, 0usize);

    while ti < t_segs.len() {
        if pi < p_segs.len() && p_segs[pi] == "**" {
            while pi + 1 < p_segs.len() && p_segs[pi + 1] == "**" {
                pi += 1;
            }
            star_pi = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if pi < p_segs.len() && glob_match_segment(p_segs[pi], t_segs[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p_segs.len() && p_segs[pi] == "**" {
        pi += 1;
    }
    pi == p_segs.len()
}

/// Lists dirty working-tree files using `git --no-optional-locks status --porcelain=v2 -z`,
/// filtered by security/ignore rules.
pub fn git_dirty_files(repo_root: &Path) -> io::Result<Vec<GitDirtyEntry>> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo_root)
        .args(["status", "--porcelain=v2", "-z", "--untracked-files=all"])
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
        for (kind, rel_path) in parse_porcelain_v2_record(&rec, &mut parts) {
            if rel_path.is_empty()
                || rel_path.ends_with('/')
                || is_sensitive_path(&rel_path)
                || is_ignored_dir_path(&rel_path)
                || is_cwignored(&rel_path, &cwignore)
            {
                continue;
            }
            entries.push(GitDirtyEntry { rel_path, kind });
        }
    }
    Ok(entries)
}

fn parse_porcelain_v2_record<'a>(
    rec: &str,
    parts: &mut impl Iterator<Item = &'a [u8]>,
) -> Vec<(DirtyKind, String)> {
    let mut out = Vec::new();
    if let Some(rest) = rec.strip_prefix("1 ") {
        let mut fields = rest.splitn(8, ' ');
        if let (Some(xy), Some(path)) = (fields.next(), fields.nth(6)) {
            out.push((classify_xy(xy), path.replace('\\', "/")));
        }
    } else if let Some(rest) = rec.strip_prefix("2 ") {
        let mut fields = rest.splitn(9, ' ');
        if let (Some(xy), Some(new_path)) = (fields.next(), fields.nth(7)) {
            let orig_path = parts.next();
            out.push((classify_xy(xy), new_path.replace('\\', "/")));
            if let Some(orig_bytes) = orig_path {
                let orig = String::from_utf8_lossy(orig_bytes).replace('\\', "/");
                if !orig.is_empty() {
                    out.push((DirtyKind::Deleted, orig));
                }
            }
        } else {
            let _ = parts.next();
        }
    } else if let Some(rest) = rec.strip_prefix("u ") {
        let mut fields = rest.splitn(10, ' ');
        if let (Some(xy), Some(path)) = (fields.next(), fields.nth(8)) {
            out.push((classify_xy(xy), path.replace('\\', "/")));
        }
    } else if let Some(path) = rec.strip_prefix("? ") {
        out.push((DirtyKind::Untracked, path.replace('\\', "/")));
    }
    out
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
    read_head_baseline_filtered_capped(repo_root, rel_path, 16 * 1024 * 1024)
}

/// Bounded streaming variant of `read_head_baseline_filtered` (`A7`): caps stdout allocation at
/// `max_file_bytes + 1` and terminates the child early if exceeded, returning `Ok(None)`.
pub fn read_head_baseline_filtered_capped(
    repo_root: &Path,
    rel_path: &str,
    max_file_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let git_rel_raw = rel_path.replace('\\', "/");
    let git_rel = git_rel_raw.trim_start_matches("./").trim_start_matches('/');
    // Prefix `./` so `<rev>:./<path>` resolves relative to `repo_root` even when `repo_root`
    // is a subdirectory workspace rather than the top-level Git root (A5).
    let spec = format!("HEAD:./{git_rel}");
    let mut child = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--filters", &spec])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut buf = Vec::new();
    let mut exceeded = false;

    let err_buf = std::thread::scope(|s| {
        let err_reader = s.spawn(move || {
            let mut local_err = Vec::new();
            if let Some(serr) = stderr {
                let _ = serr.take(4096).read_to_end(&mut local_err);
            }
            local_err
        });

        if let Some(sout) = stdout {
            let limit = (max_file_bytes as u64).saturating_add(1);
            let _ = sout.take(limit).read_to_end(&mut buf);
            exceeded = buf.len() > max_file_bytes;
        }
        if exceeded {
            let _ = child.kill();
        }
        err_reader.join().unwrap_or_default()
    });

    if exceeded {
        let _ = child.wait();
        return Ok(None);
    }

    let status = child.wait()?;
    if status.success() {
        return Ok(Some(buf));
    }

    let stderr_str = String::from_utf8_lossy(&err_buf);
    let missing_in_head = stderr_str.contains("does not exist in 'HEAD'")
        || stderr_str.contains("exists on disk, but not in 'HEAD'")
        || stderr_str.contains("Not a valid object name HEAD")
        || stderr_str.contains("Not a valid object name")
        || stderr_str.contains("bad file");

    if missing_in_head {
        Ok(None)
    } else {
        Err(io::Error::other(format!(
            "git cat-file --filters failed: {}",
            stderr_str.trim()
        )))
    }
}

/// Reads `HEAD` blobs (with `core.autocrlf`, `core.eol`, or `.gitattributes` filters applied) for a
/// batch of relative paths using cached `HEAD` tree lookups, ONE `git check-attr --stdin -z`, and ONE
/// `git cat-file --batch` by OID, capping blob allocations by `max_file_bytes`.
pub fn read_head_baselines_batch(
    repo_root: &Path,
    rel_paths: &[String],
) -> io::Result<HashMap<String, Option<Vec<u8>>>> {
    read_head_baselines_batch_capped(repo_root, rel_paths, 2 * 1024 * 1024)
}

#[derive(Debug, Clone)]
struct CachedHeadTree {
    head_oid: String,
    exact: HashMap<String, String>,
    folded: HashMap<String, (String, String)>,
}

const HEAD_TREE_CACHE_CAP: usize = 8;

type HeadTreeCacheEntry = (String, Arc<CachedHeadTree>);

fn head_tree_cache() -> &'static Mutex<VecDeque<HeadTreeCacheEntry>> {
    static CACHE: OnceLock<Mutex<VecDeque<HeadTreeCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn resolve_head_oid(repo_root: &Path) -> Option<String> {
    if let Some(git_dir) = resolve_git_dir(repo_root) {
        if let Ok(raw_head) = fs::read_to_string(git_dir.join("HEAD")) {
            let trimmed = raw_head.trim();
            if is_hex_oid(trimmed) {
                return Some(trimmed.to_ascii_lowercase());
            }
            if let Some(rest) = trimmed.strip_prefix("ref:") {
                let ref_rel = rest.trim();
                let mut candidates = Vec::with_capacity(2);
                candidates.push(git_dir.join(ref_rel));
                if let Ok(common_raw) = fs::read_to_string(git_dir.join("commondir")) {
                    let c = common_raw.trim();
                    if !c.is_empty() {
                        let cp = Path::new(c);
                        let resolved = if cp.is_absolute() {
                            cp.to_path_buf()
                        } else {
                            git_dir.join(cp)
                        };
                        candidates.push(resolved.join(ref_rel));
                    }
                }
                for cand in candidates {
                    if let Ok(ref_oid) = fs::read_to_string(cand) {
                        let r_trim = ref_oid.trim();
                        if is_hex_oid(r_trim) {
                            return Some(r_trim.to_ascii_lowercase());
                        }
                    }
                }
            }
        }
    }

    Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", "-q", "HEAD"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if is_hex_oid(&s) {
                Some(s.to_ascii_lowercase())
            } else {
                None
            }
        })
}

fn is_hex_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn load_head_tree_cached(repo_root: &Path) -> io::Result<Option<Arc<CachedHeadTree>>> {
    let Some(head_oid) = resolve_head_oid(repo_root) else {
        return Ok(None);
    };
    let repo_key = normalize_path(repo_root)
        .unwrap_or_else(|_| dunce::simplified(repo_root).to_string_lossy().into_owned());

    if let Ok(mut guard) = head_tree_cache().lock() {
        if let Some(pos) = guard
            .iter()
            .position(|(k, tree)| k == &repo_key && tree.head_oid == head_oid)
        {
            let entry = guard.remove(pos).expect("valid index");
            let cloned = Arc::clone(&entry.1);
            guard.push_back(entry);
            return Ok(Some(cloned));
        }
    }

    let ls_out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo_root)
        .args(["ls-tree", "-r", "-z", &head_oid])
        .stderr(Stdio::null())
        .output()?;

    if !ls_out.status.success() {
        return Ok(None);
    }

    let mut exact: HashMap<String, String> = HashMap::new();
    let mut folded: HashMap<String, (String, String)> = HashMap::new();
    for raw_rec in ls_out.stdout.split(|&b| b == 0) {
        if raw_rec.is_empty() {
            continue;
        }
        let rec = String::from_utf8_lossy(raw_rec);
        let Some((meta, git_path)) = rec.split_once('\t') else {
            continue;
        };
        let mut meta_parts = meta.split_whitespace();
        let (_mode, kind, oid) = (meta_parts.next(), meta_parts.next(), meta_parts.next());
        if kind == Some("blob") {
            if let Some(oid_str) = oid {
                exact.insert(git_path.to_string(), oid_str.to_string());
                let norm = normalize_rel_path(git_path);
                let git_owned = git_path.to_string();
                let oid_owned = oid_str.to_string();
                match folded.get(&norm) {
                    Some((_, existing_path)) if existing_path.as_str() <= git_owned.as_str() => {}
                    _ => {
                        folded.insert(norm, (oid_owned, git_owned));
                    }
                }
            }
        }
    }

    let tree = Arc::new(CachedHeadTree {
        head_oid,
        exact,
        folded,
    });

    if let Ok(mut guard) = head_tree_cache().lock() {
        guard.retain(|(k, _)| k != &repo_key);
        if guard.len() >= HEAD_TREE_CACHE_CAP {
            guard.pop_front();
        }
        guard.push_back((repo_key, Arc::clone(&tree)));
    }

    Ok(Some(tree))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoreAutocrlf {
    True,
    Input,
    False,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoreEol {
    Crlf,
    Lf,
    Native,
}

impl CoreEol {
    fn is_crlf(self) -> bool {
        match self {
            Self::Crlf => true,
            Self::Lf => false,
            Self::Native => cfg!(windows),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathFilterMode {
    KeepRaw,
    AutoLfToCrlf,
    ForceLfToCrlf,
    FallbackExternalFilter,
}

fn read_git_eol_config(repo_root: &Path) -> (CoreAutocrlf, CoreEol) {
    let mut autocrlf = CoreAutocrlf::False;
    let mut core_eol = CoreEol::Native;

    let Ok(out) = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo_root)
        .args(["config", "--get-regexp", "--null", r"^core\.(autocrlf|eol)$"])
        .stderr(Stdio::null())
        .output()
    else {
        return (autocrlf, core_eol);
    };

    if !out.status.success() {
        return (autocrlf, core_eol);
    }

    for raw in out.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let rec = String::from_utf8_lossy(raw);
        let (key, val_opt) = match rec.split_once('\n') {
            Some((k, v)) => (k.trim(), Some(v.trim())),
            None => (rec.trim(), None),
        };
        if key.eq_ignore_ascii_case("core.autocrlf") {
            autocrlf = match val_opt {
                None => CoreAutocrlf::True,
                Some("") => CoreAutocrlf::False,
                Some(val)
                    if val.eq_ignore_ascii_case("true")
                        || val.eq_ignore_ascii_case("yes")
                        || val.eq_ignore_ascii_case("on")
                        || val.parse::<i64>().is_ok_and(|n| n != 0) =>
                {
                    CoreAutocrlf::True
                }
                Some(val) if val.eq_ignore_ascii_case("input") => CoreAutocrlf::Input,
                _ => CoreAutocrlf::False,
            };
        } else if key.eq_ignore_ascii_case("core.eol") {
            let val = val_opt.unwrap_or("");
            core_eol = if val.eq_ignore_ascii_case("crlf") {
                CoreEol::Crlf
            } else if val.eq_ignore_ascii_case("lf") {
                CoreEol::Lf
            } else {
                CoreEol::Native
            };
        }
    }

    (autocrlf, core_eol)
}

fn resolve_batch_filter_modes(
    repo_root: &Path,
    git_paths: &[String],
    autocrlf: CoreAutocrlf,
    core_eol: CoreEol,
) -> io::Result<HashMap<String, PathFilterMode>> {
    let mut unique_paths: Vec<&str> = Vec::with_capacity(git_paths.len());
    let mut seen = std::collections::HashSet::with_capacity(git_paths.len());
    for p in git_paths {
        if seen.insert(p.as_str()) {
            unique_paths.push(p.as_str());
        }
    }

    let mut child = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo_root)
        .args([
            "check-attr",
            "--stdin",
            "-z",
            "text",
            "eol",
            "filter",
            "ident",
            "working-tree-encoding",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let mut stdout_bytes = Vec::new();
    let unique_count = unique_paths.len();
    let paths_ref = &unique_paths;

    std::thread::scope(|s| {
        let writer = s.spawn(move || {
            if let Some(mut sin) = stdin.take() {
                for p in paths_ref {
                    if sin.write_all(p.as_bytes()).is_err() || sin.write_all(&[0]).is_err() {
                        break;
                    }
                }
                let _ = sin.flush();
            }
        });

        if let Some(mut sout) = stdout {
            let _ = sout.read_to_end(&mut stdout_bytes);
        }
        let _ = writer.join();
    });

    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other("git check-attr --stdin -z failed"));
    }

    #[derive(Default)]
    struct AttrState {
        text: String,
        eol: String,
        filter: String,
        ident: String,
        encoding: String,
    }

    let mut states: HashMap<String, AttrState> = HashMap::with_capacity(unique_count);
    let mut fields = stdout_bytes.split(|&b| b == 0);
    while let (Some(p_raw), Some(a_raw), Some(v_raw)) =
        (fields.next(), fields.next(), fields.next())
    {
        if p_raw.is_empty() {
            continue;
        }
        let path = String::from_utf8_lossy(p_raw).into_owned();
        let attr = String::from_utf8_lossy(a_raw);
        let val = String::from_utf8_lossy(v_raw).into_owned();
        let entry = states.entry(path).or_default();
        match attr.as_ref() {
            "text" => entry.text = val,
            "eol" => entry.eol = val,
            "filter" => entry.filter = val,
            "ident" => entry.ident = val,
            "working-tree-encoding" => entry.encoding = val,
            _ => {}
        }
    }

    let output_crlf = match autocrlf {
        CoreAutocrlf::True => true,
        CoreAutocrlf::Input => false,
        CoreAutocrlf::False => core_eol.is_crlf(),
    };

    let mut modes = HashMap::with_capacity(states.len());
    for (path, st) in states {
        let mode = if !matches!(st.filter.as_str(), "" | "unspecified" | "unset")
            || st.ident == "set"
            || !matches!(st.encoding.as_str(), "" | "unspecified" | "unset")
        {
            PathFilterMode::FallbackExternalFilter
        } else if st.text == "unset" || st.eol == "lf" {
            PathFilterMode::KeepRaw
        } else if st.eol == "crlf" {
            if st.text == "auto" {
                PathFilterMode::AutoLfToCrlf
            } else {
                PathFilterMode::ForceLfToCrlf
            }
        } else if st.text == "set" {
            if output_crlf {
                PathFilterMode::ForceLfToCrlf
            } else {
                PathFilterMode::KeepRaw
            }
        } else if st.text == "auto" {
            if output_crlf {
                PathFilterMode::AutoLfToCrlf
            } else {
                PathFilterMode::KeepRaw
            }
        } else if autocrlf == CoreAutocrlf::True {
            PathFilterMode::AutoLfToCrlf
        } else {
            PathFilterMode::KeepRaw
        };
        modes.insert(path, mode);
    }

    Ok(modes)
}

/// Reads `HEAD` blobs (with `core.autocrlf`, `core.eol`, and `.gitattributes` filters applied) for
/// a batch of relative paths, caching `HEAD` tree OIDs and capping allocations by `max_file_bytes`.
pub fn read_head_baselines_batch_capped(
    repo_root: &Path,
    rel_paths: &[String],
    max_file_bytes: usize,
) -> io::Result<HashMap<String, Option<Vec<u8>>>> {
    let mut results = HashMap::with_capacity(rel_paths.len());
    if rel_paths.is_empty() {
        return Ok(results);
    }

    let tree = match load_head_tree_cached(repo_root) {
        Ok(Some(t)) => t,
        Ok(None) => {
            for rel in rel_paths {
                results.insert(rel.clone(), None);
            }
            return Ok(results);
        }
        Err(_) => {
            for rel in rel_paths {
                let capped = read_head_baseline_filtered_capped(repo_root, rel, max_file_bytes)
                    .unwrap_or(None);
                results.insert(rel.clone(), capped);
            }
            return Ok(results);
        }
    };

    let mut matched: Vec<(String, String, String)> = Vec::new();
    for rel in rel_paths {
        let rel_fwd = rel.replace('\\', "/");
        if let Some(oid) = tree.exact.get(&rel_fwd) {
            matched.push((rel.clone(), oid.clone(), rel_fwd));
        } else {
            let key = normalize_rel_path(rel);
            if let Some((oid, orig_git_path)) = tree.folded.get(&key) {
                matched.push((rel.clone(), oid.clone(), orig_git_path.clone()));
            } else {
                results.insert(rel.clone(), None);
            }
        }
    }

    if matched.is_empty() {
        return Ok(results);
    }

    let (autocrlf, core_eol) = read_git_eol_config(repo_root);
    let git_paths: Vec<String> = matched.iter().map(|(_, _, p)| p.clone()).collect();
    let filter_modes = match resolve_batch_filter_modes(repo_root, &git_paths, autocrlf, core_eol) {
        Ok(m) => m,
        Err(_) => {
            for (rel, _, orig_git_path) in matched {
                let capped =
                    read_head_baseline_filtered_capped(repo_root, &orig_git_path, max_file_bytes)
                        .unwrap_or(None);
                results.insert(rel, capped);
            }
            return Ok(results);
        }
    };

    let mut batch_items: Vec<(String, String, String, PathFilterMode)> =
        Vec::with_capacity(matched.len());
    let mut fallback_items: Vec<(String, String)> = Vec::new();

    for (rel, oid, orig_git_path) in matched {
        let mode = filter_modes
            .get(&orig_git_path)
            .copied()
            .unwrap_or(PathFilterMode::KeepRaw);
        if mode == PathFilterMode::FallbackExternalFilter {
            fallback_items.push((rel, orig_git_path));
        } else {
            batch_items.push((rel, oid, orig_git_path, mode));
        }
    }

    for (rel, orig_git_path) in fallback_items {
        let capped = read_head_baseline_filtered_capped(repo_root, &orig_git_path, max_file_bytes)
            .unwrap_or(None);
        results.insert(rel, capped);
    }

    if batch_items.is_empty() {
        return Ok(results);
    }

    enum BatchBlob {
        Raw(Vec<u8>),
        Oversized,
    }

    let mut unique_oids: Vec<String> = Vec::with_capacity(batch_items.len());
    let mut oid_blobs: HashMap<String, BatchBlob> = HashMap::new();
    let mut seen_oids = std::collections::HashSet::with_capacity(batch_items.len());
    for (_, oid, _, _) in &batch_items {
        if seen_oids.insert(oid.clone()) {
            unique_oids.push(oid.clone());
        }
    }

    let mut child = match Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            for (rel, _, orig_git_path, _) in batch_items {
                let capped =
                    read_head_baseline_filtered_capped(repo_root, &orig_git_path, max_file_bytes)
                        .unwrap_or(None);
                results.insert(rel, capped);
            }
            return Ok(results);
        }
    };

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let specs: Vec<String> = unique_oids.iter().map(|oid| format!("{oid}\n")).collect();

    std::thread::scope(|s| {
        let writer = s.spawn(move || {
            if let Some(mut sin) = stdin.take() {
                for spec in &specs {
                    if sin.write_all(spec.as_bytes()).is_err() {
                        break;
                    }
                }
                let _ = sin.flush();
            }
        });

        if let Some(sout) = stdout {
            let mut reader = BufReader::new(sout);
            let mut header = String::new();
            for oid in &unique_oids {
                header.clear();
                let Ok(n) = reader.read_line(&mut header) else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let trimmed = header.trim_end_matches(['\r', '\n']);
                if trimmed.ends_with(" missing") || trimmed.ends_with(" ambiguous") {
                    continue;
                }
                let mut parts = trimmed.split_whitespace();
                let (_resp_oid, kind, size_str) = (parts.next(), parts.next(), parts.next());
                let (Some(kind), Some(Ok(size))) = (kind, size_str.map(str::parse::<usize>))
                else {
                    break;
                };
                if size > max_file_bytes {
                    let to_skip = (size as u64).saturating_add(1);
                    if io::copy(&mut reader.by_ref().take(to_skip), &mut io::sink()).is_err() {
                        break;
                    }
                    if kind == "blob" {
                        oid_blobs.insert(oid.clone(), BatchBlob::Oversized);
                    }
                    continue;
                }
                let mut payload = vec![0u8; size];
                if reader.read_exact(&mut payload).is_err() {
                    break;
                }
                let mut lf = [0u8; 1];
                let _ = reader.read_exact(&mut lf);
                if kind == "blob" {
                    oid_blobs.insert(oid.clone(), BatchBlob::Raw(payload));
                }
            }
        }
        let _ = writer.join();
    });

    let _ = child.wait();

    for (rel, oid, orig_git_path, mode) in batch_items {
        match oid_blobs.get(&oid) {
            Some(BatchBlob::Raw(raw)) => {
                let converted = match mode {
                    PathFilterMode::KeepRaw | PathFilterMode::FallbackExternalFilter => raw.clone(),
                    PathFilterMode::AutoLfToCrlf => apply_auto_lf_to_crlf(raw.clone()),
                    PathFilterMode::ForceLfToCrlf => apply_force_lf_to_crlf(raw.clone()),
                };
                results.insert(rel, Some(converted));
            }
            Some(BatchBlob::Oversized) => {
                results.insert(rel, None);
            }
            None => {
                let capped =
                    read_head_baseline_filtered_capped(repo_root, &orig_git_path, max_file_bytes)
                        .unwrap_or(None);
                results.insert(rel, capped);
            }
        }
    }

    Ok(results)
}

fn apply_auto_lf_to_crlf(raw: Vec<u8>) -> Vec<u8> {
    if raw.contains(&0) || raw.contains(&b'\r') || !raw.contains(&b'\n') {
        return raw;
    }
    let lf_count = raw.iter().filter(|&&b| b == b'\n').count();
    let mut out = Vec::with_capacity(raw.len() + lf_count);
    for &b in &raw {
        if b == b'\n' {
            out.push(b'\r');
        }
        out.push(b);
    }
    out
}

fn apply_force_lf_to_crlf(raw: Vec<u8>) -> Vec<u8> {
    if !raw.contains(&b'\n') {
        return raw;
    }
    let lf_count = raw.iter().filter(|&&b| b == b'\n').count();
    let mut out = Vec::with_capacity(raw.len() + lf_count);
    let mut prev = 0u8;
    for &b in &raw {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    out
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
