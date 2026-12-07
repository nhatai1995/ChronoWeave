//! Thin wrappers over the `git` CLI. The process environment is sanitized by
//! [`crate::safety::apply_git_environment`] before any of these run, and every mutating call
//! asserts it is operating on the scratch clone (AC-SAFE-06).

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

/// Oldest-first first-parent history of HEAD.
pub fn first_parent_commits(repo: &Path) -> BenchResult<Vec<String>> {
    let raw = run(repo, &["rev-list", "--first-parent", "--reverse", "HEAD"])?;
    Ok(String::from_utf8_lossy(&raw).lines().map(str::to_string).collect())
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

/// `git diff-tree -r -z --no-renames --raw a b`, parsed.
pub fn diff_tree(repo: &Path, from: &str, to: &str) -> BenchResult<Vec<TreeChange>> {
    let raw = run(repo, &["diff-tree", "-r", "-z", "--no-renames", "--raw", from, to])?;
    parse_raw_diff(&raw)
}

fn parse_raw_diff(raw: &[u8]) -> BenchResult<Vec<TreeChange>> {
    let fields: Vec<&[u8]> = raw.split(|b| *b == 0).filter(|f| !f.is_empty()).collect();
    let mut changes = Vec::with_capacity(fields.len() / 2);
    for pair in fields.chunks(2) {
        let [meta, path] = pair else {
            return Err(BenchError::Git("diff-tree output has a dangling field".into()));
        };
        let meta = String::from_utf8_lossy(meta);
        let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let [_, new_mode, _, _, status] = parts.as_slice() else {
            return Err(BenchError::Git(format!("unexpected diff-tree record `{meta}`")));
        };
        changes.push(TreeChange {
            path: String::from_utf8_lossy(path).into_owned(),
            new_mode: (*new_mode).to_string(),
            deleted: status.starts_with('D'),
        });
    }
    Ok(changes)
}

/// Lets git itself write `paths` as they are in `sha` (real EOL/attribute handling), worktree only.
pub fn restore_worktree(repo: &ScratchPath, sha: &str, paths: &[String]) -> BenchResult<()> {
    if paths.is_empty() {
        return Ok(());
    }
    assert_scratch_git_dir(repo)?;
    let source = format!("--source={sha}");
    let args = ["restore", source.as_str(), "--worktree", "--pathspec-from-file=-", "--pathspec-file-nul"];
    let stdin = paths.join("\0").into_bytes();
    run_with_stdin(repo.as_path(), &args, Some(&stdin)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_raw_diff_with_spaces_and_deletes() {
        let raw = b":100644 100644 aaa bbb M\0src/a file.rs\0:100644 000000 ccc 000 D\0old.txt\0";
        let changes = parse_raw_diff(raw).expect("parse");
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].path, "src/a file.rs");
        assert!(!changes[0].deleted);
        assert!(changes[1].deleted);
        assert_eq!(changes[1].new_mode, "000000");
    }
}
