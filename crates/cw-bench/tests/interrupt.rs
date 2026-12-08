//! AC-SAFE-10: a raised stop flag ends the replay as `interrupted` and the scratch dir is cleaned.
//! Own test binary: it mutates the process environment, which must not race other tests.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use cw_bench::noise::Runner;
use cw_bench::replay::{run_replay, ReplayConfig};
use cw_bench::safety::{self, Guard, ScratchDir};

fn git(repo: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=bench", "-c", "user.email=bench@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(repo)
        .status()
        .expect("git")
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn ac_safe_10_stop_flag_ends_replay_as_interrupted_and_cleans_up() {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = dunce::canonicalize(tmp.path()).expect("canon");
    let source = root.join("source");
    fs::create_dir_all(&source).expect("mkdir");
    git(&source, &["init", "-q"]);
    fs::write(source.join("a.txt"), "1\n").expect("write");
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "c1"]);
    fs::write(source.join("a.txt"), "2\n").expect("write");
    git(&source, &["commit", "-qam", "c2"]);

    let scratch = ScratchDir::create(&root, &Guard::new(Vec::new())).expect("scratch");
    let hooks = scratch.subdir("no-hooks").expect("hooks");
    safety::apply_git_environment(&safety::git_environment(scratch.root(), hooks.as_path()));
    let cfg = ReplayConfig {
        corpus_name: "fixture".into(),
        source: source.clone(),
        runner: Runner::Npm,
        seed: 1,
        target_events: 100,
        deadline: None,
        stop: Arc::new(AtomicBool::new(true)),
    };
    let outcome = run_replay(&scratch, cfg).expect("replay");
    assert_eq!(outcome.stopped_reason, "interrupted");
    assert_eq!(outcome.events, 0);
    let scratch_root = scratch.root().to_path_buf();
    scratch.cleanup().expect("cleanup");
    assert!(!scratch_root.exists());
}
