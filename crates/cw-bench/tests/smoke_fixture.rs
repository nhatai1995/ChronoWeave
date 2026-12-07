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

/// c1 base; c2 edit+create; c3 delete+edit; c4 symlink+gitlink; c5 edit.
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
    fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").expect("write");
    commit_all(repo, "c5");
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
    let replay = &r1["replay"];
    assert_eq!(replay["stopped_reason"], "history_exhausted");
    assert_eq!(replay["mix"]["real_edit"], 4, "a.txt x2, c.txt create, b.ts edit");
    assert_eq!(replay["mix"]["real_delete"], 1);
    assert_eq!(replay["skipped"]["symlink"], 1);
    assert_eq!(replay["skipped"]["gitlink"], 1);
    assert_eq!(replay["db_row_counts"]["file_revisions"], 5);
    assert_eq!(replay["event_stream_hash"], r2["replay"]["event_stream_hash"]);
    assert_eq!(replay["db_row_counts"], r2["replay"]["db_row_counts"]);
    assert!(out1.join("summary.md").exists());
    assert_no_corpus_leak(&fx, &out1, &head_before);

    // Read the index mtime before any `git status` here: status may refresh (rewrite) the index itself.
    let index_after = fs::metadata(fx.source.join(".git/index")).and_then(|m| m.modified()).expect("mtime");
    assert_eq!(index_after, index_mtime, "source index must not be rewritten");
    assert_eq!(git(&fx.source, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(git(&fx.source, &["--no-optional-locks", "status", "--porcelain"]), "");
    let leftovers: Vec<_> = fs::read_dir(&fx.scratch_base).expect("read").collect();
    assert!(leftovers.is_empty(), "scratch dir must be cleaned up");
}

/// AC-SAFE-12: results carry aggregates only — no corpus paths, file names, or the private HEAD SHA.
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
