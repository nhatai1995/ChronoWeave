//! Turns a source repo's first-parent history into per-commit file changes in a scratch clone.

use std::fs;
use std::path::Path;

use crate::gitcmd::{self, LoggedCommit, TreeChange};
use crate::safety::{is_safe_corpus_path, ScratchPath};
use crate::BenchResult;

const MODE_SYMLINK: &str = "120000";
const MODE_GITLINK: &str = "160000";

/// Why a history path was not materialized (reported as `skipped`).
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkipCounts {
    pub symlink: u64,
    pub gitlink: u64,
    pub unsafe_path: u64,
}

impl SkipCounts {
    fn add(&mut self, other: &Self) {
        self.symlink += other.symlink;
        self.gitlink += other.gitlink;
        self.unsafe_path += other.unsafe_path;
    }
}

/// What replaying one commit will do, computed once from `git log` when the corpus opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPlan {
    pub sha: String,
    pub written: Vec<String>,
    pub deleted: Vec<String>,
    pub skipped: SkipCounts,
}

impl CommitPlan {
    fn from_log(commit: LoggedCommit) -> Self {
        let mut skipped = SkipCounts::default();
        let (written, deleted) = partition_changes(commit.changes, &mut skipped);
        Self { sha: commit.sha, written, deleted, skipped }
    }
}

/// The files of one commit that were written or deleted in the scratch worktree.
#[derive(Debug, Clone)]
pub struct AppliedCommit {
    pub sha: String,
    pub written: Vec<String>,
    pub deleted: Vec<String>,
}

/// Change totals over the replayable commits (all but the root), used to size the run (D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeTotals {
    pub file_changes: u64,
    pub commits_with_writes: u64,
}

/// A scratch clone positioned at the root of the replayed history.
#[derive(Debug)]
pub struct Corpus {
    pub name: String,
    pub source_head: String,
    pub worktree: ScratchPath,
    plans: Vec<CommitPlan>,
    pub skipped: SkipCounts,
}

impl Corpus {
    /// Clones `source` into `worktree`, plans every commit, and checks out the oldest one.
    pub fn open(name: &str, source: &Path, worktree: ScratchPath) -> BenchResult<Self> {
        gitcmd::clone_no_checkout(source, &worktree)?;
        let plans: Vec<CommitPlan> =
            gitcmd::first_parent_log(worktree.as_path())?.into_iter().map(CommitPlan::from_log).collect();
        let source_head = gitcmd::head_sha(worktree.as_path())?;
        if let Some(root) = plans.first() {
            gitcmd::checkout_detached(&worktree, &root.sha)?;
        }
        Ok(Self { name: name.to_string(), source_head, worktree, plans, skipped: SkipCounts::default() })
    }

    pub fn commit_count(&self) -> usize {
        self.plans.len()
    }

    /// The plan for commit `index`; index 0 is the root, which `open` already checked out.
    pub fn plan(&self, index: usize) -> Option<&CommitPlan> {
        self.plans.get(index)
    }

    pub fn change_totals(&self) -> ChangeTotals {
        let replayable = self.plans.iter().skip(1);
        ChangeTotals {
            file_changes: replayable.clone().map(|p| (p.written.len() + p.deleted.len()) as u64).sum(),
            commits_with_writes: replayable.filter(|p| !p.written.is_empty()).count() as u64,
        }
    }

    /// Fails unless git still resolves this scratch clone (called at open and at segment closes).
    pub fn assert_clone(&self) -> BenchResult<()> {
        gitcmd::assert_scratch_git_dir(&self.worktree)
    }

    /// Applies commit `index` (>= 1) on top of the worktree: git writes changed files, we delete removed ones.
    pub fn materialize(&mut self, index: usize) -> BenchResult<Option<AppliedCommit>> {
        let Some(plan) = self.plans.get(index).filter(|_| index >= 1).cloned() else {
            return Ok(None);
        };
        gitcmd::restore_worktree(&self.worktree, &plan.sha, &plan.written)?;
        for path in &plan.deleted {
            self.delete_file(path)?;
        }
        self.skipped.add(&plan.skipped);
        Ok(Some(AppliedCommit { sha: plan.sha, written: plan.written, deleted: plan.deleted }))
    }

    /// Writes `bytes` at `rel` without following links (planted episodes and intermediates).
    /// Returns false, counted as `unsafe_path`, when the path or what is on disk there is unsafe.
    pub fn write_file(&mut self, rel: &str, bytes: &[u8]) -> BenchResult<bool> {
        let Some(full) = self.safe_target(rel) else {
            self.skipped.unsafe_path += 1;
            return Ok(false);
        };
        match fs::symlink_metadata(&full) {
            Ok(meta) if !meta.is_file() => {
                self.skipped.unsafe_path += 1;
                return Ok(false);
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)?;
                }
            }
            Err(e) => return Err(e.into()),
        }
        fs::write(&full, bytes)?;
        Ok(true)
    }

    /// History-safe (AC-SAFE-08) and resolved by `cw-core`'s validator, so links are never followed out.
    fn safe_target(&self, rel: &str) -> Option<std::path::PathBuf> {
        if !is_safe_corpus_path(rel) {
            return None;
        }
        let root = self.worktree.as_path();
        cw_core::git::resolve_safe_workspace_rel_path(root, rel).map(|safe_rel| root.join(safe_rel))
    }

    /// Removes a plain file at `rel` (history deletes, finished planted episodes); never follows links.
    pub fn delete_file(&mut self, rel: &str) -> BenchResult<()> {
        let Some(full) = self.safe_target(rel) else {
            self.skipped.unsafe_path += 1;
            return Ok(());
        };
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

    fn corpus_in(dir: &Path) -> Corpus {
        let worktree = crate::safety::ScratchPath::for_test(dir.to_path_buf());
        Corpus { name: "t".into(), source_head: String::new(), worktree, plans: Vec::new(), skipped: SkipCounts::default() }
    }

    #[test]
    fn write_file_creates_parents_and_overwrites_plain_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut corpus = corpus_in(tmp.path());
        assert!(corpus.write_file("src/new dir/a.ts", b"one").expect("write"));
        assert!(corpus.write_file("src/new dir/a.ts", b"two").expect("write"));
        assert_eq!(fs::read(tmp.path().join("src/new dir/a.ts")).expect("read"), b"two");
    }

    #[test]
    fn write_file_refuses_unsafe_paths_and_directories() {
        let tmp = tempfile::tempdir().expect("tmp");
        fs::create_dir_all(tmp.path().join("adir")).expect("mkdir");
        let mut corpus = corpus_in(tmp.path());
        for rel in [".git/config", "../escape.txt", "x:stream", "adir"] {
            assert!(!corpus.write_file(rel, b"x").expect("write"), "{rel} must be refused");
        }
        assert_eq!(corpus.skipped.unsafe_path, 4);
        assert!(!tmp.path().join(".git").exists());
        assert!(tmp.path().join("adir").is_dir());
    }
}
