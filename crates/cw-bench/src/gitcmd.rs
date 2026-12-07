//! Thin wrappers over the `git` CLI. The process environment is sanitized by
//! [`crate::safety::apply_git_environment`] before any of these run (AC-SAFE-06). Clone, checkout
//! and reset assert they operate on the scratch clone; the per-commit `restore_worktree` relies on
//! the asserts at open and every segment close, plus `.git`-filtered paths and the ceiling dir.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::safety::{canonicalize_lenient, is_within, ScratchPath};
use crate::{BenchError, BenchResult};

fn git_err(args: &[&str], detail: impl std::fmt::Display) -> BenchError {
    BenchError::Git(format!("git {} failed: {detail}", args.join(" ")))
}

/// Runs git in `cwd` and returns stdout; non-zero exit is an error carrying stderr.
pub fn run(cwd: &Path, args: &[&str]) -> BenchResult<Vec<u8>> {
    run_with_stdin(cwd, args, None)
}

fn run_with_stdin(cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> BenchResult<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.arg("--literal-pathspecs").args(args).current_dir(cwd);
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| git_err(args, e))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(bytes).map_err(|e| git_err(args, e))?;
    }
    let output = child.wait_with_output().map_err(|e| git_err(args, e))?;
    if !output.status.success() {
        return Err(git_err(args, String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(output.stdout)
}

fn stdout_line(cwd: &Path, args: &[&str]) -> BenchResult<String> {
    Ok(String::from_utf8_lossy(&run(cwd, args)?).trim().to_string())
}

pub fn version() -> String {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

pub fn head_sha(repo: &Path) -> BenchResult<String> {
    stdout_line(repo, &["rev-parse", "HEAD"])
}

/// `git check-ignore` verdict for `path` inside `repo`; any error counts as "not ignored".
pub fn is_ignored(repo: &Path, path: &Path) -> bool {
    Command::new("git")
        .args(["check-ignore", "-q", "--no-index"])
        .arg(path)
        .current_dir(repo)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Clones `source` into the scratch path without hardlinks or checkout (AC-SAFE-07).
pub fn clone_no_checkout(source: &Path, dest: &ScratchPath) -> BenchResult<()> {
    let src = source.display().to_string();
    let args = ["clone", "-q", "--no-checkout", "--no-hardlinks", "-c", "core.symlinks=false",
        "-c", "core.protectNTFS=true", &src, "."];
    run(dest.as_path(), &args)?;
    assert_scratch_git_dir(dest)
}

/// Fails unless git resolves `repo/.git` of the scratch clone itself (guards against `GIT_DIR`).
pub fn assert_scratch_git_dir(repo: &ScratchPath) -> BenchResult<()> {
    let reported = stdout_line(repo.as_path(), &["rev-parse", "--absolute-git-dir"])?;
    let reported = canonicalize_lenient(Path::new(&reported))?;
    let expected = canonicalize_lenient(&repo.as_path().join(".git"))?;
    if is_within(&reported, &expected) && is_within(&expected, &reported) {
        return Ok(());
    }
    Err(BenchError::Unsafe(format!(
        "git resolved {} instead of scratch clone {}",
        reported.display(),
        expected.display()
    )))
}

pub fn checkout_detached(repo: &ScratchPath, sha: &str) -> BenchResult<()> {
    assert_scratch_git_dir(repo)?;
    run(repo.as_path(), &["checkout", "-q", "-f", "--detach", sha]).map(|_| ())
}

/// Moves HEAD and index to `sha` without touching the worktree (a simulated commit).
pub fn reset_mixed(repo: &ScratchPath, sha: &str) -> BenchResult<()> {
    assert_scratch_git_dir(repo)?;
    run(repo.as_path(), &["reset", "-q", "--mixed", sha]).map(|_| ())
}

/// One changed path between two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChange {
    pub path: String,
    /// Mode in the newer tree (`000000` when deleted).
    pub new_mode: String,
    pub deleted: bool,
}

/// One first-parent commit with its changes against its first parent (the root: against nothing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedCommit {
    pub sha: String,
    pub changes: Vec<TreeChange>,
}

/// Oldest-first first-parent history of HEAD with every commit's raw diff, in one git call.
pub fn first_parent_log(repo: &Path) -> BenchResult<Vec<LoggedCommit>> {
    let args = ["log", "--first-parent", "--reverse", "--diff-merges=first-parent", "--no-renames",
        "--raw", "-z", "--format=%x01%H", "HEAD"];
    parse_log(&run(repo, &args)?)
}

/// Parses NUL-separated tokens in order (header, then meta/path pairs). Paths are consumed by
/// position, never matched, so a path containing `\x01` or a newline cannot fake a header.
fn parse_log(raw: &[u8]) -> BenchResult<Vec<LoggedCommit>> {
    let mut commits: Vec<LoggedCommit> = Vec::new();
    let mut tokens = raw.split(|b| *b == 0);
    while let Some(token) = tokens.next() {
        let token = token.strip_prefix(b"\n").unwrap_or(token);
        if token.is_empty() {
            continue;
        }
        if let Some(sha) = token.strip_prefix(b"\x01") {
            let sha = String::from_utf8_lossy(sha).into_owned();
            commits.push(LoggedCommit { sha, changes: Vec::new() });
            continue;
        }
        // Output ends with NUL, so a missing path shows up as one final empty token.
        let path = tokens.next().filter(|p| !p.is_empty())
            .ok_or_else(|| BenchError::Git("git log output has a dangling record".into()))?;
        let commit = commits.last_mut().ok_or_else(|| BenchError::Git("git log record before any commit".into()))?;
        commit.changes.push(parse_change(token, path)?);
    }
    Ok(commits)
}

fn parse_change(meta: &[u8], path: &[u8]) -> BenchResult<TreeChange> {
    let meta = String::from_utf8_lossy(meta);
    let Some(fields) = meta.strip_prefix(':') else {
        return Err(BenchError::Git(format!("unexpected git log record `{meta}`")));
    };
    let parts: Vec<&str> = fields.split(' ').collect();
    let [_, new_mode, _, _, status] = parts.as_slice() else {
        return Err(BenchError::Git(format!("unexpected git log record `{meta}`")));
    };
    Ok(TreeChange {
        path: String::from_utf8_lossy(path).into_owned(),
        new_mode: (*new_mode).to_string(),
        deleted: status.starts_with('D'),
    })
}

/// Lets git itself write `paths` as they are in `sha` (real EOL/attribute handling), worktree only.
/// Hot path (once per commit): the caller asserts the clone at open and at every segment close.
pub fn restore_worktree(repo: &ScratchPath, sha: &str, paths: &[String]) -> BenchResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let source = format!("--source={sha}");
    let args = ["restore", source.as_str(), "--worktree", "--pathspec-from-file=-", "--pathspec-file-nul"];
    let stdin = paths.join("\0").into_bytes();
    run_with_stdin(repo.as_path(), &args, Some(&stdin)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_log_with_empty_commits_spaces_and_deletes() {
        let raw = b"\x01aaa\0\x01bbb\0\n:100644 100644 a1 b1 M\0src/a file.rs\0:100644 000000 c1 00 D\0old.txt\0\x01ccc\0";
        let commits = parse_log(raw).expect("parse");
        let shas: Vec<&str> = commits.iter().map(|c| c.sha.as_str()).collect();
        assert_eq!(shas, ["aaa", "bbb", "ccc"]);
        assert!(commits[0].changes.is_empty());
        assert_eq!(commits[1].changes.len(), 2);
        assert_eq!(commits[1].changes[0].path, "src/a file.rs");
        assert!(!commits[1].changes[0].deleted);
        assert!(commits[1].changes[1].deleted);
        assert_eq!(commits[1].changes[1].new_mode, "000000");
    }

    #[test]
    fn a_path_that_looks_like_a_header_stays_a_path() {
        let raw = b"\x01aaa\0\n:000000 100644 00 a1 A\0\x01evil\0";
        let commits = parse_log(raw).expect("parse");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].changes[0].path, "\x01evil");
    }

    #[test]
    fn dangling_meta_is_an_error() {
        assert!(parse_log(b"\x01aaa\0\n:000000 100644 00 a1 A\0").is_err());
    }
}
