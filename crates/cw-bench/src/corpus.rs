//! Turns a source repo's first-parent history into per-commit file changes in a scratch clone.

use std::fs;
use std::path::Path;

use crate::gitcmd::{self, TreeChange};
use crate::safety::{is_safe_corpus_path, ScratchPath};
use crate::BenchResult;

const MODE_SYMLINK: &str = "120000";
const MODE_GITLINK: &str = "160000";

/// Why a history path was not materialized (reported as `skipped`).
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct SkipCounts {
    pub symlink: u64,
    pub gitlink: u64,
    pub unsafe_path: u64,
}

/// The files of one commit that were written or deleted in the scratch worktree.
#[derive(Debug, Clone)]
pub struct AppliedCommit {
    pub sha: String,
    pub written: Vec<String>,
    pub deleted: Vec<String>,
}

/// A scratch clone positioned at the root of the replayed history.
#[derive(Debug)]
pub struct Corpus {
    pub name: String,
    pub source_head: String,
    pub worktree: ScratchPath,
    commits: Vec<String>,
    pub skipped: SkipCounts,
}

impl Corpus {
    /// Clones `source` into `worktree` and checks out its oldest first-parent commit.
    pub fn open(name: &str, source: &Path, worktree: ScratchPath) -> BenchResult<Self> {
        gitcmd::clone_no_checkout(source, &worktree)?;
        let commits = gitcmd::first_parent_commits(worktree.as_path())?;
        let source_head = gitcmd::head_sha(worktree.as_path())?;
        if let Some(root) = commits.first() {
            gitcmd::checkout_detached(&worktree, root)?;
        }
        Ok(Self { name: name.to_string(), source_head, worktree, commits, skipped: SkipCounts::default() })
    }

    pub fn commit_count(&self) -> usize {
        self.commits.len()
    }

    /// The oldest commit, which the worktree starts at.
    pub fn base_commit(&self) -> Option<&str> {
        self.commits.first().map(String::as_str)
    }

    /// Applies commit `index` (>= 1) on top of the worktree: git writes changed files, we delete removed ones.
    pub fn apply(&mut self, index: usize) -> BenchResult<Option<AppliedCommit>> {
        let (Some(prev), Some(sha)) = (self.commits.get(index.wrapping_sub(1)), self.commits.get(index)) else {
            return Ok(None);
        };
        let sha = sha.clone();
        let changes = gitcmd::diff_tree(self.worktree.as_path(), prev, &sha)?;
        let (written, deleted) = partition_changes(changes, &mut self.skipped);
        gitcmd::restore_worktree(&self.worktree, &sha, &written)?;
        for path in &deleted {
            self.delete_file(path)?;
        }
        Ok(Some(AppliedCommit { sha, written, deleted }))
    }

    /// Deletes through `cw-core`'s path validator so symlinks/junctions can never be followed out.
    fn delete_file(&mut self, rel: &str) -> BenchResult<()> {
        let root = self.worktree.as_path();
        let Some(safe_rel) = cw_core::git::resolve_safe_workspace_rel_path(root, rel) else {
            self.skipped.unsafe_path += 1;
            return Ok(());
        };
        let full = root.join(safe_rel);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_file() => fs::remove_file(&full)?,
            // Not a plain file (dir, link): never follow or remove it.
            Ok(_) => self.skipped.unsafe_path += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

/// Splits history changes into files to write and files to delete; everything unsafe is counted
/// in `skipped` and never touches the disk (AC-SAFE-08).
fn partition_changes(changes: Vec<TreeChange>, skipped: &mut SkipCounts) -> (Vec<String>, Vec<String>) {
    let mut written = Vec::new();
    let mut deleted = Vec::new();
    for change in changes {
        if !is_safe_corpus_path(&change.path) {
            skipped.unsafe_path += 1;
        } else if change.deleted {
            deleted.push(change.path);
        } else if change.new_mode == MODE_SYMLINK {
            skipped.symlink += 1;
        } else if change.new_mode == MODE_GITLINK {
            skipped.gitlink += 1;
        } else {
            written.push(change.path);
        }
    }
    (written, deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, mode: &str, deleted: bool) -> TreeChange {
        TreeChange { path: path.to_string(), new_mode: mode.to_string(), deleted }
    }

    #[test]
    fn ac_safe_08_unsafe_history_paths_are_counted_not_materialized() {
        let mut skipped = SkipCounts::default();
        let changes = vec![
            change(".git/config", "100644", false),
            change(".GIT./hooks/post-checkout", "100755", false),
            change("a/../../escape.txt", "100644", false),
            change("x:stream", "100644", false),
            change("/abs/path", "100644", true),
            change("link", MODE_SYMLINK, false),
            change("sub", MODE_GITLINK, false),
            change("src/ok.ts", "100644", false),
            change("src/gone.ts", "000000", true),
        ];
        let (written, deleted) = partition_changes(changes, &mut skipped);
        assert_eq!(written, vec!["src/ok.ts".to_string()]);
        assert_eq!(deleted, vec!["src/gone.ts".to_string()]);
        assert_eq!((skipped.unsafe_path, skipped.symlink, skipped.gitlink), (5, 1, 1));
    }
}
