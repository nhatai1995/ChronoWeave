//! Guards that keep the benchmark away from real user data and source repos (spec AC-SAFE-*).
//!
//! Every path handed to `cw-core` is a [`ScratchPath`], which can only be built inside a
//! [`ScratchDir`] this process created. Protected roots are compared after canonicalization,
//! case-insensitively on Windows, in both directions.

use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{BenchError, BenchResult};

pub const MARKER_FILE: &str = ".cw-bench-owned";

fn unsafe_err(msg: impl Into<String>) -> BenchError {
    BenchError::Unsafe(msg.into())
}

/// Resolves `path` to an absolute canonical path even if its tail does not exist yet:
/// the nearest existing ancestor is canonicalized and the missing components re-appended.
/// Fails closed on any `..` (Windows resolves it lexically, POSIX does not) or when nothing
/// can be canonicalized.
pub fn canonicalize_lenient(path: &Path) -> BenchResult<PathBuf> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(unsafe_err(format!("path {} must not contain `..`", path.display())));
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut existing = absolute.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    while !existing.exists() {
        let name = existing
            .file_name()
            .ok_or_else(|| unsafe_err(format!("cannot resolve {}", absolute.display())))?;
        tail.push(name.to_os_string());
        existing = existing
            .parent()
            .ok_or_else(|| unsafe_err(format!("no existing ancestor for {}", absolute.display())))?;
    }
    let mut resolved = dunce::canonicalize(existing)
        .map_err(|e| unsafe_err(format!("cannot canonicalize {}: {e}", existing.display())))?;
    for name in tail.iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

fn comparable_components(path: &Path) -> Vec<String> {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| {
            let text = match c {
                // `\\?\C:` and `C:` (likewise verbatim vs plain UNC) name the same place.
                Component::Prefix(prefix) => normalize_prefix(prefix.kind())
                    .unwrap_or_else(|| c.as_os_str().to_string_lossy().into_owned()),
                _ => c.as_os_str().to_string_lossy().into_owned(),
            };
            if cfg!(windows) {
                // Windows drops trailing dots/spaces when it creates `name.`, so compare without them.
                text.trim_end_matches(['.', ' ']).to_lowercase()
            } else if cfg!(target_os = "macos") {
                // APFS is case-insensitive by default; on a case-sensitive volume this only refuses more.
                text.to_lowercase()
            } else {
                text
            }
        })
        .collect()
}

fn normalize_prefix(kind: Prefix<'_>) -> Option<String> {
    match kind {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Some(format!("{}:", char::from(letter))),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Some(format!(
            r"\\{}\{}",
            server.to_string_lossy(),
            share.to_string_lossy()
        )),
        _ => None,
    }
}

/// True when `child` equals `parent` or lies beneath it. Both must already be canonical.
pub fn is_within(child: &Path, parent: &Path) -> bool {
    let child_parts = comparable_components(child);
    let parent_parts = comparable_components(parent);
    child_parts.len() >= parent_parts.len() && child_parts[..parent_parts.len()] == parent_parts[..]
}

fn overlaps(a: &Path, b: &Path) -> bool {
    is_within(a, b) || is_within(b, a)
}

/// A directory the benchmark must never write into, delete, or contain.
#[derive(Debug, Clone)]
pub struct ProtectedRoot {
    pub label: String,
    pub path: PathBuf,
    /// Output may live inside this root only where git ignores it (the ChronoWeave repo itself).
    pub out_allowed_if_gitignored: bool,
}

impl ProtectedRoot {
    pub fn new(label: &str, path: &Path, out_allowed_if_gitignored: bool) -> BenchResult<Self> {
        Ok(Self {
            label: label.to_string(),
            path: canonicalize_lenient(path)?,
            out_allowed_if_gitignored,
        })
    }
}

// The one sanctioned call: the real data dir is resolved only to keep away from it.
#[allow(clippy::disallowed_methods)]
fn real_data_dir() -> Option<PathBuf> {
    cw_core::config::data_dir().ok()
}

/// Real data dirs (env override AND default location), source repos, and the ChronoWeave repo.
pub fn protected_roots(sources: &[PathBuf], chronoweave_root: &Path) -> BenchResult<Vec<ProtectedRoot>> {
    let mut roots = Vec::new();
    if let Some(dir) = real_data_dir() {
        roots.push(ProtectedRoot::new("chronoweave data dir", &dir, false)?);
    }
    if let Some(local) = dirs::data_local_dir() {
        roots.push(ProtectedRoot::new("default chronoweave data dir", &local.join("ChronoWeave"), false)?);
    }
    for source in sources {
        roots.push(ProtectedRoot::new("source corpus repo", source, false)?);
    }
    roots.push(ProtectedRoot::new("chronoweave repo", chronoweave_root, true)?);
    Ok(roots)
}

/// Decides whether a path is allowed for scratch data or for results.
#[derive(Debug, Clone)]
pub struct Guard {
    roots: Vec<ProtectedRoot>,
}

impl Guard {
    pub fn new(roots: Vec<ProtectedRoot>) -> Self {
        Self { roots }
    }

    /// Scratch data may not overlap any protected root in either direction (AC-SAFE-01/02).
    pub fn check_scratch(&self, path: &Path) -> BenchResult<PathBuf> {
        let canonical = canonicalize_lenient(path)?;
        for root in &self.roots {
            if overlaps(&canonical, &root.path) {
                return Err(unsafe_err(format!(
                    "scratch path {} overlaps {} {}",
                    canonical.display(),
                    root.label,
                    root.path.display()
                )));
            }
        }
        Ok(canonical)
    }

    /// A parent dir we are about to create something in must not lie inside a protected root.
    pub fn check_parent(&self, path: &Path) -> BenchResult<PathBuf> {
        let canonical = canonicalize_lenient(path)?;
        if let Some(root) = self.roots.iter().find(|r| is_within(&canonical, &r.path)) {
            return Err(unsafe_err(format!("{} is inside {} {}", canonical.display(), root.label, root.path.display())));
        }
        Ok(canonical)
    }

    /// Output may sit inside an `out_allowed_if_gitignored` root only where git ignores it.
    pub fn check_out(&self, path: &Path, is_gitignored: &dyn Fn(&Path, &Path) -> bool) -> BenchResult<PathBuf> {
        let canonical = canonicalize_lenient(path)?;
        for root in &self.roots {
            if is_within(&root.path, &canonical) {
                return Err(unsafe_err(format!("output {} contains {}", canonical.display(), root.label)));
            }
            let inside = is_within(&canonical, &root.path);
            if inside && !(root.out_allowed_if_gitignored && is_gitignored(&root.path, &canonical)) {
                return Err(unsafe_err(format!(
                    "output {} is inside {} {} and not git-ignored",
                    canonical.display(),
                    root.label,
                    root.path.display()
                )));
            }
        }
        Ok(canonical)
    }
}

pub const OUT_LOCK_FILE: &str = ".cw-bench-out.lock";

/// Creates the output dir and claims it with a `create_new` lock file, so an existing non-empty
/// dir or a concurrent run on the same dir is refused instead of overwritten (AC-SAFE-11).
pub fn prepare_out_dir(out: &Path) -> BenchResult<()> {
    if out.exists() {
        let mut entries = fs::read_dir(out)?;
        if entries.next().is_some() {
            return Err(unsafe_err(format!("output dir {} exists and is not empty", out.display())));
        }
    } else {
        fs::create_dir_all(out)?;
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out.join(OUT_LOCK_FILE))
        .map_err(|e| unsafe_err(format!("output dir {} is already claimed: {e}", out.display())))?;
    Ok(())
}

/// Undoes [`prepare_out_dir`] after a failed run: removes our lock file, then the dir if now empty.
/// Best effort; anything else in the dir is left alone.
pub fn release_out_claim(out: &Path) {
    if let Err(e) = fs::remove_file(out.join(OUT_LOCK_FILE)) {
        eprintln!("cw-bench: could not release {}: {e}", out.display());
        return;
    }
    // `remove_dir` only succeeds on an empty dir, so this can never delete foreign files.
    let _ = fs::remove_dir(out);
}

/// A path proven to live inside the scratch dir; the only kind of path given to `cw-core`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchPath(PathBuf);

impl ScratchPath {
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf) -> Self {
        Self(path)
    }
}

/// AC-SAFE-09: before `create_checkpoint`/`rollback_checkpoint`, the workspace root must lie
/// inside the scratch dir and be exactly the root the scratch DB recorded for that workspace.
pub fn check_checkpoint_root(scratch_root: &Path, root: &Path, db_root: &str) -> BenchResult<()> {
    let root = canonicalize_lenient(root)?;
    if !is_within(&root, &canonicalize_lenient(scratch_root)?) {
        return Err(unsafe_err(format!("checkpoint root {} is outside the scratch dir", root.display())));
    }
    let recorded = canonicalize_lenient(Path::new(db_root))?;
    if !(is_within(&root, &recorded) && is_within(&recorded, &root)) {
        return Err(unsafe_err(format!("checkpoint root {} differs from the DB workspace root", root.display())));
    }
    Ok(())
}

/// A fresh, uniquely named temp dir owned by this run, marked with a nonce for safe cleanup.
#[derive(Debug)]
pub struct ScratchDir {
    root: PathBuf,
    nonce: String,
    /// Set once cleaned up or deliberately kept; otherwise `Drop` cleans up (e.g. on panic).
    settled: bool,
}

impl ScratchDir {
    /// Creates the dir under `base` (normally the OS temp dir) and validates it against `guard`.
    pub fn create(base: &Path, guard: &Guard) -> BenchResult<Self> {
        // Check before writing anything: the parent must not lie inside a protected root (AC-SAFE-01).
        let base = guard.check_parent(base)?;
        let created = tempfile::Builder::new().prefix("cw-bench-").tempdir_in(&base)?.keep();
        let root = match guard.check_scratch(&created) {
            Ok(root) => root,
            Err(e) => {
                // Freshly created and empty: a non-recursive remove can only delete our own dir.
                let _ = fs::remove_dir(&created);
                return Err(e);
            }
        };
        let nonce = make_nonce(&root);
        fs::write(root.join(MARKER_FILE), &nonce)?;
        Ok(Self { root, nonce, settled: false })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Joins a relative path made only of normal components and creates it as a directory.
    pub fn subdir(&self, rel: &str) -> BenchResult<ScratchPath> {
        let rel_path = Path::new(rel);
        if !rel_path.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(unsafe_err(format!("scratch subdir `{rel}` must be relative and plain")));
        }
        let full = self.root.join(rel_path);
        fs::create_dir_all(&full)?;
        Ok(ScratchPath(full))
    }

    /// Deletes the dir only if it still carries this run's marker (AC-SAFE-10).
    pub fn cleanup(mut self) -> BenchResult<()> {
        self.settled = true;
        self.remove_owned()
    }

    /// Leaves the dir on disk (for debugging) and returns its path.
    pub fn keep(mut self) -> PathBuf {
        self.settled = true;
        self.root.clone()
    }

    fn remove_owned(&self) -> BenchResult<()> {
        let marker = fs::read_to_string(self.root.join(MARKER_FILE))
            .map_err(|e| unsafe_err(format!("marker missing in {}: {e}", self.root.display())))?;
        if marker != self.nonce {
            return Err(unsafe_err(format!("marker mismatch in {}", self.root.display())));
        }
        fs::remove_dir_all(&self.root)?;
        Ok(())
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if let Err(e) = self.remove_owned() {
            eprintln!("cw-bench: could not remove scratch dir {}: {e}", self.root.display());
        }
    }
}

fn make_nonce(root: &Path) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let seed = format!("{}|{}|{}", root.display(), std::process::id(), nanos);
    blake3::hash(seed.as_bytes()).to_hex().to_string()
}

/// Characters Windows refuses in file names; rejected on every OS so skip counts match across platforms.
const WINDOWS_INVALID_CHARS: [char; 7] = ['<', '>', '"', '|', '?', '*', '\\'];

/// Git-relative path from history that is safe to materialize (AC-SAFE-08).
pub fn is_safe_corpus_path(path: &str) -> bool {
    let has_bad_char = path.chars().any(|c| c.is_control() || c == ':' || WINDOWS_INVALID_CHARS.contains(&c));
    if path.is_empty() || has_bad_char || path.starts_with('/') {
        return false;
    }
    path.split('/').all(is_safe_segment)
}

fn is_safe_segment(segment: &str) -> bool {
    if segment.is_empty() || segment == "." || segment == ".." {
        return false;
    }
    let folded = segment.trim_end_matches(['.', ' ']).to_lowercase();
    folded != ".git" && !folded.starts_with("git~") && !is_windows_device_name(&folded)
}

/// `nul`, `con.txt`, `com1 .log`… open a device instead of a file on Windows, whatever the extension.
fn is_windows_device_name(folded_segment: &str) -> bool {
    let stem = folded_segment.split('.').next().unwrap_or_default().trim_end_matches(' ');
    if matches!(stem, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$") {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit: Vec<char> = chars.collect();
    (prefix == "com" || prefix == "lpt") && matches!(digit[..], [d] if d.is_ascii_digit() || "¹²³".contains(d))
}

/// Environment for every git process (ours and the ones `cw-core` spawns): no inherited
/// `GIT_*`, discovery fenced at the scratch root, hooks/fsmonitor off, no LFS smudge (AC-SAFE-06/07).
pub fn git_environment(scratch_root: &Path, empty_hooks_dir: &Path) -> Vec<(String, String)> {
    let config = [
        ("core.hooksPath", empty_hooks_dir.display().to_string()),
        ("core.fsmonitor", "false".to_string()),
        ("core.symlinks", "false".to_string()),
        ("core.protectNTFS", "true".to_string()),
    ];
    let mut vars = vec![
        ("GIT_CEILING_DIRECTORIES".to_string(), scratch_root.display().to_string()),
        ("GIT_LFS_SKIP_SMUDGE".to_string(), "1".to_string()),
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        ("GIT_CONFIG_COUNT".to_string(), config.len().to_string()),
    ];
    for (i, (key, value)) in config.iter().enumerate() {
        vars.push((format!("GIT_CONFIG_KEY_{i}"), (*key).to_string()));
        vars.push((format!("GIT_CONFIG_VALUE_{i}"), value.clone()));
    }
    vars
}

/// Removes every inherited `GIT_*` variable, then installs `vars`.
/// Must run on the main thread before any other thread starts.
pub fn apply_git_environment(vars: &[(String, String)]) {
    let inherited: Vec<OsString> = std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| k.to_string_lossy().to_uppercase().starts_with("GIT_"))
        .collect();
    for key in inherited {
        std::env::remove_var(key);
    }
    for (key, value) in vars {
        std::env::set_var(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard_with(root: &Path, allow_if_ignored: bool) -> Guard {
        Guard::new(vec![ProtectedRoot::new("protected", root, allow_if_ignored).expect("root")])
    }

    #[test]
    fn ac_safe_01_scratch_inside_protected_root_is_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        let guard = guard_with(tmp.path(), false);
        let err = guard.check_scratch(&tmp.path().join("nested/scratch"));
        assert!(matches!(err, Err(BenchError::Unsafe(_))));
    }

    #[test]
    fn ac_safe_02_scratch_containing_protected_root_is_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        let guard = guard_with(&tmp.path().join("data"), false);
        assert!(matches!(guard.check_scratch(tmp.path()), Err(BenchError::Unsafe(_))));
    }

    #[test]
    fn ac_safe_01_sibling_scratch_is_allowed() {
        let tmp = tempfile::tempdir().expect("tmp");
        let guard = guard_with(&tmp.path().join("data"), false);
        assert!(guard.check_scratch(&tmp.path().join("data-bench")).is_ok());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn ac_safe_01_comparison_ignores_case_on_windows_and_macos() {
        let tmp = tempfile::tempdir().expect("tmp");
        let guard = guard_with(&tmp.path().join("Data"), false);
        let upper = PathBuf::from(tmp.path().display().to_string().to_uppercase()).join("DATA").join("x");
        assert!(matches!(guard.check_scratch(&upper), Err(BenchError::Unsafe(_))));
    }

    #[cfg(windows)]
    #[test]
    fn ac_safe_01_verbatim_prefix_matches_plain_drive_prefix() {
        assert!(is_within(Path::new(r"\\?\C:\Data\x\deep"), Path::new(r"c:\data")));
        assert!(is_within(Path::new(r"C:\Data\x"), Path::new(r"\\?\C:\data")));
        assert!(is_within(Path::new(r"\\?\UNC\srv\share\a"), Path::new(r"\\srv\share")));
        assert!(!is_within(Path::new(r"\\?\D:\Data\x"), Path::new(r"C:\Data")));
    }

    #[cfg(windows)]
    #[test]
    fn ac_safe_01_trailing_dots_are_ignored_on_windows() {
        assert!(is_within(Path::new(r"C:\a\B.\x"), Path::new(r"c:\a\b")));
    }

    #[test]
    fn ac_safe_11_failed_run_releases_only_its_own_claim() {
        let tmp = tempfile::tempdir().expect("tmp");
        let out = tmp.path().join("out");
        prepare_out_dir(&out).expect("claim");
        release_out_claim(&out);
        assert!(!out.exists());
        prepare_out_dir(&out).expect("claim again");
        fs::write(out.join("keep.txt"), "x").expect("write");
        release_out_claim(&out);
        assert!(out.join("keep.txt").exists(), "foreign files survive");
    }

    #[test]
    fn ac_safe_01_scratch_is_not_created_inside_protected_base() {
        let tmp = tempfile::tempdir().expect("tmp");
        let guard = guard_with(tmp.path(), false);
        assert!(matches!(ScratchDir::create(tmp.path(), &guard), Err(BenchError::Unsafe(_))));
        assert_eq!(fs::read_dir(tmp.path()).expect("read").count(), 0, "nothing may be written first");
    }

    #[test]
    fn ac_safe_11_claimed_out_dir_is_refused_for_a_second_run() {
        let tmp = tempfile::tempdir().expect("tmp");
        let out = tmp.path().join("out");
        prepare_out_dir(&out).expect("first claim");
        assert!(matches!(prepare_out_dir(&out), Err(BenchError::Unsafe(_))));
    }

    #[test]
    fn ac_safe_03_missing_tail_with_parent_dir_fails_closed() {
        let tmp = tempfile::tempdir().expect("tmp");
        let sneaky = tmp.path().join("missing").join("..");
        assert!(matches!(canonicalize_lenient(&sneaky), Err(BenchError::Unsafe(_))));
    }

    #[test]
    fn ac_safe_01_out_inside_repo_needs_gitignore() {
        let tmp = tempfile::tempdir().expect("tmp");
        let guard = guard_with(tmp.path(), true);
        let out = tmp.path().join("eval/runs/1");
        assert!(guard.check_out(&out, &|_, _| false).is_err());
        assert!(guard.check_out(&out, &|_, _| true).is_ok());
    }

    #[test]
    fn ac_safe_02_out_containing_protected_root_is_refused_even_if_ignored() {
        let tmp = tempfile::tempdir().expect("tmp");
        let guard = guard_with(&tmp.path().join("repo"), true);
        assert!(guard.check_out(tmp.path(), &|_, _| true).is_err());
    }

    #[test]
    fn ac_safe_11_non_empty_out_dir_is_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        fs::write(tmp.path().join("old.json"), "{}").expect("write");
        assert!(matches!(prepare_out_dir(tmp.path()), Err(BenchError::Unsafe(_))));
    }

    #[test]
    fn ac_safe_10_cleanup_refuses_when_marker_was_tampered() {
        let base = tempfile::tempdir().expect("tmp");
        let guard = Guard::new(Vec::new());
        let scratch = ScratchDir::create(base.path(), &guard).expect("scratch");
        let root = scratch.root().to_path_buf();
        fs::write(root.join(MARKER_FILE), "someone else").expect("write");
        assert!(matches!(scratch.cleanup(), Err(BenchError::Unsafe(_))));
        assert!(root.exists());
    }

    #[test]
    fn ac_safe_10_cleanup_removes_owned_dir() {
        let base = tempfile::tempdir().expect("tmp");
        let scratch = ScratchDir::create(base.path(), &Guard::new(Vec::new())).expect("scratch");
        let root = scratch.root().to_path_buf();
        scratch.subdir("a/b").expect("subdir");
        scratch.cleanup().expect("cleanup");
        assert!(!root.exists());
    }

    #[test]
    fn ac_safe_01_subdir_rejects_escape() {
        let base = tempfile::tempdir().expect("tmp");
        let scratch = ScratchDir::create(base.path(), &Guard::new(Vec::new())).expect("scratch");
        assert!(scratch.subdir("../x").is_err());
        assert!(scratch.subdir("a/../../x").is_err());
    }

    #[test]
    fn ac_safe_08_dangerous_corpus_paths_are_rejected() {
        for bad in [".git/config", ".GIT/x", "a/.git./x", "GIT~1/config", "a/../b", "/abs", "c:/x", "a\\b", "x:stream"] {
            assert!(!is_safe_corpus_path(bad), "{bad} should be rejected");
        }
        for good in ["src/main.rs", "dir with space/file.ts", ".gitattributes", ".github/workflows/ci.yml"] {
            assert!(is_safe_corpus_path(good), "{good} should be accepted");
        }
    }

    #[test]
    fn ac_safe_08_windows_device_names_and_invalid_chars_are_rejected() {
        let bad = [
            "NUL", "con", "a/aux.txt", "prn.tar.gz", "src/Com1", "lpt9.log", "COM¹", "conin$", "CONOUT$.txt",
            "nul .txt", "a/nul./b", "q?.ts", "a<b", "a>b", "a|b", "a\"b", "a*b", "tab\there",
        ];
        for path in bad {
            assert!(!is_safe_corpus_path(path), "{path} should be rejected");
        }
        for good in ["console.ts", "nullable.rs", "com10.txt", "lpt.md", "auxiliary/x", "src/connect.ts", "con-fig"] {
            assert!(is_safe_corpus_path(good), "{good} should be accepted");
        }
    }

    #[test]
    fn ac_safe_06_git_environment_fences_discovery_and_disables_hooks() {
        let vars = git_environment(Path::new("/scratch"), Path::new("/scratch/no-hooks"));
        let get = |k: &str| vars.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        assert_eq!(get("GIT_CEILING_DIRECTORIES").as_deref(), Some(Path::new("/scratch").display().to_string().as_str()));
        assert_eq!(get("GIT_LFS_SKIP_SMUDGE").as_deref(), Some("1"));
        assert!(vars.iter().any(|(_, v)| v == "core.hooksPath"));
        assert!(vars.iter().all(|(k, _)| k != "GIT_DIR"));
    }

    #[test]
    fn ac_safe_07_git_environment_disables_fsmonitor_and_symlinks() {
        let vars = git_environment(Path::new("/scratch"), Path::new("/scratch/no-hooks"));
        let value_of = |key: &str| {
            let idx = vars.iter().find(|(_, v)| v == key).map(|(k, _)| k.trim_start_matches("GIT_CONFIG_KEY_").to_string())?;
            vars.iter().find(|(k, _)| *k == format!("GIT_CONFIG_VALUE_{idx}")).map(|(_, v)| v.clone())
        };
        assert_eq!(value_of("core.fsmonitor").as_deref(), Some("false"));
        assert_eq!(value_of("core.symlinks").as_deref(), Some("false"));
        assert_eq!(value_of("core.protectNTFS").as_deref(), Some("true"));
    }

    #[test]
    fn ac_safe_09_checkpoint_root_outside_scratch_is_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        let scratch = tmp.path().join("scratch");
        let other = tmp.path().join("other");
        fs::create_dir_all(&scratch).expect("mkdir");
        fs::create_dir_all(&other).expect("mkdir");
        let db_root = other.display().to_string();
        assert!(matches!(check_checkpoint_root(&scratch, &other, &db_root), Err(BenchError::Unsafe(_))));
    }

    #[test]
    fn ac_safe_09_checkpoint_root_must_match_db_root() {
        let tmp = tempfile::tempdir().expect("tmp");
        let worktree = tmp.path().join("worktree");
        let sibling = tmp.path().join("sibling");
        fs::create_dir_all(&worktree).expect("mkdir");
        fs::create_dir_all(&sibling).expect("mkdir");
        let sibling_root = sibling.display().to_string();
        assert!(matches!(check_checkpoint_root(tmp.path(), &worktree, &sibling_root), Err(BenchError::Unsafe(_))));
        let parent_root = tmp.path().display().to_string();
        assert!(check_checkpoint_root(tmp.path(), &worktree, &parent_root).is_err(), "a parent is not the same root");
        let same = worktree.display().to_string();
        assert!(check_checkpoint_root(tmp.path(), &worktree, &same).is_ok());
    }
}
