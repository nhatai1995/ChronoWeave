//! End-to-end: replay a 5-commit fixture through the real binary and check counts, determinism,
//! cleanup, and that the source repo is untouched even with a hostile inherited `GIT_DIR`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=bench", "-c", "user.email=bench@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(repo)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("spawn git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_all(repo: &Path, msg: &str) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", msg]);
}

/// c1 base; c2 edit+create; c3 delete+edit; c4 symlink+gitlink; c4b `.GIT/x`; c5 edit (drops `.GIT/x`).
fn build_fixture(repo: &Path) {
    fs::create_dir_all(repo.join("dir with space")).expect("mkdir");
    git(repo, &["init", "-q"]);
    fs::write(repo.join(".gitattributes"), "* text=auto\n").expect("write");
    fs::write(repo.join("a.txt"), "one\n").expect("write");
    fs::write(repo.join("dir with space/b.ts"), "export const b = 1;\n").expect("write");
    commit_all(repo, "c1");
    fs::write(repo.join("a.txt"), "one\ntwo\n").expect("write");
    fs::write(repo.join("c.txt"), "temp\n").expect("write");
    commit_all(repo, "c2");
    fs::remove_file(repo.join("c.txt")).expect("rm");
    fs::write(repo.join("dir with space/b.ts"), "export const b = 2;\n").expect("write");
    commit_all(repo, "c3");
    let target = git(repo, &["rev-parse", "HEAD:a.txt"]);
    git(repo, &["update-index", "--add", "--cacheinfo", &format!("120000,{target},link")]);
    let head = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["update-index", "--add", "--cacheinfo", &format!("160000,{head},sub")]);
    git(repo, &["commit", "-q", "-m", "c4"]);
    add_dotgit_commit(repo, &target);
    fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").expect("write");
    commit_all(repo, "c5");
}

/// A commit adding `.GIT/x`. Git refuses that path in the index under any config, so the tree is
/// built with `mktree`; the index keeps the old tree, so the next commit deletes the path again.
fn add_dotgit_commit(repo: &Path, blob: &str) {
    let subtree = git_stdin(repo, &["mktree"], &format!("100644 blob {blob}\tx\n"));
    let listing = git(repo, &["ls-tree", "HEAD"]);
    let tree = git_stdin(repo, &["mktree"], &format!("{listing}\n040000 tree {subtree}\t.GIT\n"));
    let commit = git(repo, &["commit-tree", &tree, "-p", "HEAD", "-m", "c4b"]);
    git(repo, &["reset", "-q", "--soft", &commit]);
}

fn git_stdin(repo: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn git");
    child.stdin.take().expect("stdin").write_all(input.as_bytes()).expect("write stdin");
    let out = child.wait_with_output().expect("wait git");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    scratch_base: PathBuf,
    root: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = dunce::canonicalize(tmp.path()).expect("canon");
    let source = root.join("source");
    let scratch_base = root.join("scratch");
    fs::create_dir_all(&source).expect("mkdir");
    fs::create_dir_all(&scratch_base).expect("mkdir");
    build_fixture(&source);
    Fixture { _tmp: tmp, source, scratch_base, root }
}

fn run_bench(fx: &Fixture, out: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cw-bench"))
        .args(["run", "--tier", "smoke", "--target-events", "1000", "--seed", "7"])
        .arg("--rydex-path").arg(&fx.source)
        .arg("--out").arg(out)
        .arg("--temp-base").arg(&fx.scratch_base)
        // Hostile environment: git would act on the source repo if these leaked through.
        .env("GIT_DIR", fx.source.join(".git"))
        .env("GIT_WORK_TREE", &fx.source)
        .env("GIT_INDEX_FILE", fx.source.join(".git").join("index"))
        .output()
        .expect("spawn cw-bench")
}

fn read_results(out: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(out.join("results.json")).expect("results.json")).expect("json")
}

#[test]
fn ac_safe_05_ac_safe_06_ac_safe_12_replays_fixture_deterministically_without_touching_source() {
    let fx = fixture();
    // Settle the index once (racy-git refresh) so only a write by cw-bench could change it later.
    git(&fx.source, &["status", "--porcelain"]);
    let head_before = git(&fx.source, &["rev-parse", "HEAD"]);
    let index_mtime = fs::metadata(fx.source.join(".git/index")).and_then(|m| m.modified()).expect("mtime");

    let out1 = fx.root.join("out1");
    let first = run_bench(&fx, &out1);
    assert!(first.status.success(), "run 1: {}", String::from_utf8_lossy(&first.stderr));
    let out2 = fx.root.join("out2");
    let second = run_bench(&fx, &out2);
    assert!(second.status.success(), "run 2: {}", String::from_utf8_lossy(&second.stderr));

    let r1 = read_results(&out1);
    let r2 = read_results(&out2);
    assert_eq!(r1["schema"], 5);
    assert_eq!(r1["stopped_reason"], "history_exhausted");
    let corpus = &r1["corpora"][0];
    assert_eq!(corpus["commits_replayed"], 5);
    assert_eq!(corpus["mix"]["real_edit"], 4, "a.txt x2, c.txt create, b.ts edit");
    assert_eq!(corpus["mix"]["real_delete"], 1);
    assert_eq!(corpus["skipped"]["symlink"], 1);
    assert_eq!(corpus["skipped"]["gitlink"], 1);
    assert_eq!(corpus["skipped"]["unsafe_path"], 2, "`.GIT/x` add (c4b) and delete (c5) are counted, never applied");
    // 4 writing commits host one planted episode (4 revisions + 2 commands).
    let completed = corpus["episodes"]["completed"].as_u64().expect("completed");
    assert_eq!(completed, 1);
    assert_eq!(corpus["mix"]["planted"].as_u64(), Some(6 * completed));
    let truth: Value = serde_json::from_str(&fs::read_to_string(out1.join("ground_truth.json")).expect("truth")).expect("json");
    assert_eq!(truth.as_array().map(Vec::len), Some(completed as usize));
    // Probes ran (and rolled back): exactly the 5 replayed plus the planted revisions.
    assert_eq!(r1["db_row_counts"]["file_revisions"].as_u64(), Some(5 + 4 * completed));
    assert_eq!(r1["event_stream_hash"], r2["event_stream_hash"]);
    assert_eq!(r1["db_row_counts"], r2["db_row_counts"]);
    assert_eq!(corpus["segments"], r2["corpora"][0]["segments"]);
    assert_tables_aligned(&fs::read_to_string(out1.join("summary.md")).expect("summary.md"));
    assert_no_corpus_leak(&fx, &out1, &head_before);

    // Read the index mtime before any `git status` here: status may refresh (rewrite) the index itself.
    let index_after = fs::metadata(fx.source.join(".git/index")).and_then(|m| m.modified()).expect("mtime");
    assert_eq!(index_after, index_mtime, "source index must not be rewritten");
    assert_eq!(git(&fx.source, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(git(&fx.source, &["--no-optional-locks", "status", "--porcelain"]), "");
    let leftovers: Vec<_> = fs::read_dir(&fx.scratch_base).expect("read").collect();
    assert!(leftovers.is_empty(), "scratch dir must be cleaned up");
}

#[test]
fn deciles_follow_the_estimate_and_carry_probes_and_a_final_checkpoint() {
    let fx = fixture();
    let out = fx.root.join("out");
    let result = run_bench(&fx, &out);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let r = read_results(&out);
    // D5: history is far shorter than the 1000-event target, so deciles cover the estimate.
    assert_eq!(r["planned_events"], r["estimated_events"]);
    assert!(r["planned_events"].as_u64().expect("planned") < 1000);
    for op in ["probe_fts", "probe_timeline", "probe_capsule", "probe_record_tx", "git_apply_commit"] {
        let by_decile = r["latency"][op]["by_decile"].as_array().unwrap_or_else(|| panic!("{op} missing"));
        assert_eq!(by_decile.len(), 10, "{op}");
        assert!(!by_decile[0].is_null(), "{op} has a first-decile sample");
    }
    let segments = r["corpora"][0]["segments"].as_array().expect("segments");
    assert_eq!(segments.len(), 1, "one segment, checkpointed at finish");
    assert_eq!((segments[0]["first_commit"].as_u64(), segments[0]["last_commit"].as_u64()), (Some(1), Some(5)));
    assert_eq!(r["db_row_counts"]["checkpoints"], 1);
}

/// AC-SAFE-12: results carry aggregates only — no corpus paths, file names, or the private HEAD SHA.
/// Every markdown table row has as many cells as its header (a short header shifts columns).
fn assert_tables_aligned(md: &str) {
    let mut header_cells: Option<usize> = None;
    for line in md.lines() {
        if !line.starts_with('|') {
            header_cells = None;
            continue;
        }
        let cells = line.matches('|').count();
        match header_cells {
            None => header_cells = Some(cells),
            Some(n) => assert_eq!(cells, n, "misaligned table row: {line}"),
        }
    }
}

fn assert_no_corpus_leak(fx: &Fixture, out: &Path, head_sha: &str) {
    for name in ["results.json", "summary.md"] {
        let text = fs::read_to_string(out.join(name)).expect("read output");
        let source = fx.source.display().to_string();
        for needle in [source.as_str(), "a.txt", "dir with space", "b.ts", head_sha] {
            assert!(!text.contains(needle), "{name} leaks `{needle}`");
        }
    }
}

#[test]
fn ac_safe_04_ignores_the_real_config_file() {
    let fx = fixture();
    // A config.toml that fails to parse: loading it would abort the run.
    let fake_data = fx.root.join("fake-data");
    fs::create_dir_all(&fake_data).expect("mkdir");
    fs::write(fake_data.join("config.toml"), "this is = = not toml [[[").expect("write");
    let out = fx.root.join("out");
    let result = Command::new(env!("CARGO_BIN_EXE_cw-bench"))
        .args(["run", "--target-events", "50"])
        .arg("--rydex-path").arg(&fx.source)
        .arg("--out").arg(&out)
        .arg("--temp-base").arg(&fx.scratch_base)
        .env("CW_DATA_DIR", &fake_data)
        .output()
        .expect("spawn");
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let entries: Vec<_> = fs::read_dir(&fake_data).expect("read").collect();
    assert_eq!(entries.len(), 1, "the data dir must stay untouched");
}

#[test]
fn ac_safe_11_failed_run_does_not_leave_output_claimed() {
    let fx = fixture();
    let out = fx.root.join("out");
    let failing = Command::new(env!("CARGO_BIN_EXE_cw-bench"))
        .args(["run", "--target-events", "10"])
        .arg("--rydex-path").arg(&fx.source)
        .arg("--out").arg(&out)
        .arg("--temp-base").arg(&fx.source)
        .output()
        .expect("spawn");
    assert!(!failing.status.success());
    assert!(!out.exists(), "a failed run must release its output claim");
}

#[test]
fn ac_safe_11_refuses_non_empty_output_dir() {
    let fx = fixture();
    let out = fx.root.join("taken");
    fs::create_dir_all(&out).expect("mkdir");
    fs::write(out.join("keep.json"), "{}").expect("write");
    let result = run_bench(&fx, &out);
    assert!(!result.status.success());
    assert_eq!(fs::read_to_string(out.join("keep.json")).expect("read"), "{}");
}

/// Regression (doubt review round 2): a >260-char path canonicalizes to `\\?\C:\…` while the
/// protected root stays `C:\…`; the guard must still see the output as inside the source repo.
#[test]
fn ac_safe_01_refuses_long_output_path_inside_source_repo() {
    let fx = fixture();
    let mut deep = fx.source.clone();
    for i in 0..12 {
        deep.push(format!("d{i}xxxxxxxxxxxxxxxxxxxxxxxxxxx"));
    }
    fs::create_dir_all(&deep).expect("mkdir deep");
    let out = deep.join("outdeep");
    let result = Command::new(env!("CARGO_BIN_EXE_cw-bench"))
        .args(["run", "--target-events", "10"])
        .arg("--rydex-path").arg(&fx.source)
        .arg("--out").arg(&out)
        .arg("--temp-base").arg(&fx.scratch_base)
        .output()
        .expect("spawn");
    assert!(!result.status.success(), "stderr: {}", String::from_utf8_lossy(&result.stderr));
    assert!(String::from_utf8_lossy(&result.stderr).contains("refused (safety)"));
    assert!(!out.exists(), "nothing may be written inside the source repo");
}

#[test]
fn ac_safe_01_refuses_scratch_inside_source_repo() {
    let fx = fixture();
    let out = fx.root.join("out");
    let result = Command::new(env!("CARGO_BIN_EXE_cw-bench"))
        .args(["run", "--target-events", "10"])
        .arg("--rydex-path").arg(&fx.source)
        .arg("--out").arg(&out)
        .arg("--temp-base").arg(&fx.source)
        .output()
        .expect("spawn");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("refused (safety)"));
    assert_eq!(git(&fx.source, &["status", "--porcelain"]), "");
}
