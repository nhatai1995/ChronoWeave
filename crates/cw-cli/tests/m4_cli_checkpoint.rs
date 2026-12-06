use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn cw_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cw")
}

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "dev@example.com"],
        &["config", "user.name", "Dev"],
        &["add", "."],
        &["commit", "-m", "init"],
    ] {
        let out = Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    }
}

fn run_cw(cwd: &Path, data_dir: &Path, args: &[&str]) -> Output {
    Command::new(cw_bin())
        .current_dir(cwd)
        .env("CW_DATA_DIR", data_dir)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cli_checkpoint_list_run_autocheckpoint_dry_run_and_rollback() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    assert!(run_cw(repo.path(), data.path(), &["init"]).status.success());

    let saved_code = "pub fn saved() -> i32 { 10 }\n";
    fs::write(repo.path().join("src/lib.rs"), saved_code).unwrap();

    let cp_out = run_cw(repo.path(), data.path(), &["checkpoint", "before-risky"]);
    assert!(
        cp_out.status.success(),
        "checkpoint failed: {}",
        String::from_utf8_lossy(&cp_out.stderr)
    );
    assert!(String::from_utf8_lossy(&cp_out.stdout).contains("label=before-risky"));

    // `cw run` with dirty files creates an auto:cw-run:* checkpoint automatically.
    #[cfg(windows)]
    let run_out = run_cw(
        repo.path(),
        data.path(),
        &["run", "--", "cmd", "/c", "echo", "hello"],
    );
    #[cfg(not(windows))]
    let run_out = run_cw(repo.path(), data.path(), &["run", "--", "echo", "hello"]);
    assert!(run_out.status.success());

    let list_out = run_cw(repo.path(), data.path(), &["checkpoint", "--list"]);
    assert!(list_out.status.success());
    let list_txt = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_txt.contains("before-risky"), "list={list_txt}");
    assert!(list_txt.contains("auto:cw-run:"), "list={list_txt}");

    // Mutate file, test `--dry-run`, then real rollback.
    let broken_code = "pub fn broken() {}\n";
    fs::write(repo.path().join("src/lib.rs"), broken_code).unwrap();

    let dry_out = run_cw(
        repo.path(),
        data.path(),
        &["rollback", "before-risky", "--dry-run"],
    );
    assert!(dry_out.status.success());
    assert!(String::from_utf8_lossy(&dry_out.stdout).contains("[dry-run]"));
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        broken_code
    );

    let rb_out = run_cw(repo.path(), data.path(), &["rollback", "before-risky"]);
    assert!(
        rb_out.status.success(),
        "rollback failed: {}",
        String::from_utf8_lossy(&rb_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        saved_code
    );

    // N3: CLI checkpoint delete (`cw checkpoint delete <label>` and `--delete <label>`).
    let del1 = run_cw(repo.path(), data.path(), &["checkpoint", "delete", "before-risky"]);
    assert!(
        del1.status.success(),
        "checkpoint delete failed: {}",
        String::from_utf8_lossy(&del1.stderr)
    );
    assert!(String::from_utf8_lossy(&del1.stdout).contains("Deleted checkpoint"));
    let list_after = run_cw(repo.path(), data.path(), &["checkpoint", "--list"]);
    assert!(list_after.status.success());
    assert!(!String::from_utf8_lossy(&list_after.stdout).contains("before-risky"));

    // UX guards: blank `--delete ""` and bare `cw checkpoint delete` must fail safely.
    let empty_flag = run_cw(repo.path(), data.path(), &["checkpoint", "--delete", ""]);
    assert!(!empty_flag.status.success());
    let missing_tgt = run_cw(repo.path(), data.path(), &["checkpoint", "delete"]);
    assert!(!missing_tgt.status.success());
}

#[test]
fn antigravity_plugin_bundle_manifests_are_valid() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let plugin_root = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("plugin")
        .join("chronoweave");

    let plugin_json: Value =
        serde_json::from_str(&fs::read_to_string(plugin_root.join("plugin.json")).unwrap())
            .unwrap();
    assert_eq!(plugin_json["name"], "chronoweave");
    assert_eq!(plugin_json["suggestedPrompts"].as_array().unwrap().len(), 3);

    let mcp_json: Value =
        serde_json::from_str(&fs::read_to_string(plugin_root.join("mcp_config.json")).unwrap())
            .unwrap();
    assert_eq!(mcp_json["mcpServers"]["chronoweave"]["command"], "chronoweave-mcp");

    let hooks_json: Value =
        serde_json::from_str(&fs::read_to_string(plugin_root.join("hooks.json")).unwrap())
            .unwrap();
    for ev in ["SessionStart", "PreToolUse", "PostToolUse", "Stop"] {
        assert!(hooks_json["chronoweave"].get(ev).is_some(), "missing {ev}");
    }

    let rules_md = fs::read_to_string(plugin_root.join("rules").join("AGENTS.md")).unwrap();
    assert!(!rules_md.starts_with("---"), "rules/AGENTS.md must have no YAML frontmatter");

    let skill_md = fs::read_to_string(
        plugin_root
            .join("skills")
            .join("chronoweave-context")
            .join("SKILL.md"),
    )
    .unwrap()
    .replace("\r\n", "\n");
    assert!(skill_md.starts_with("---\nname: chronoweave-context\n"));
}

#[test]
fn m31_plugin_install_writes_absolute_binary_paths() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    let plugin_dest = TempDir::new().unwrap();

    let out = run_cw(
        repo.path(),
        data.path(),
        &["plugin", "install", "--target", &plugin_dest.path().to_string_lossy()],
    );
    assert!(
        out.status.success(),
        "cw plugin install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    for rel in [
        "plugin.json",
        "README.md",
        "hooks.json",
        "mcp_config.json",
        "rules/AGENTS.md",
        "skills/chronoweave-context/SKILL.md",
    ] {
        assert!(
            plugin_dest.path().join(rel).is_file(),
            "missing installed plugin file `{rel}`"
        );
    }

    let hooks_raw = fs::read_to_string(plugin_dest.path().join("hooks.json")).unwrap();
    let hooks_val: Value = serde_json::from_str(&hooks_raw).unwrap();
    let ss_cmd = hooks_val["chronoweave"]["SessionStart"][0]["command"]
        .as_str()
        .unwrap();
    assert!(
        ss_cmd.starts_with('"') && !ss_cmd.starts_with("cw "),
        "installed hooks.json must pin absolute cw path, got `{ss_cmd}`"
    );
    let cw_exe_str = ss_cmd
        .strip_prefix('"')
        .and_then(|s| s.split_once('"'))
        .map(|(p, _)| p)
        .unwrap();
    assert!(
        Path::new(cw_exe_str).is_absolute(),
        "hooks.json cw path must be absolute: `{cw_exe_str}`"
    );
    assert!(
        ss_cmd.contains("hook antigravity SessionStart"),
        "unexpected SessionStart command `{ss_cmd}`"
    );

    let mcp_raw = fs::read_to_string(plugin_dest.path().join("mcp_config.json")).unwrap();
    let mcp_val: Value = serde_json::from_str(&mcp_raw).unwrap();
    let mcp_cmd = mcp_val["mcpServers"]["chronoweave"]["command"]
        .as_str()
        .unwrap();
    assert!(
        Path::new(mcp_cmd).is_absolute(),
        "A6: mcp_config.json command must be an absolute path, got `{mcp_cmd}`"
    );

    // A6 fail-closed check: isolated copy of cw without sibling/PATH chronoweave-mcp refuses unless --allow-bare-mcp.
    let isolated = TempDir::new().unwrap();
    let cw_copy = isolated.path().join(
        Path::new(cw_bin())
            .file_name()
            .unwrap(),
    );
    fs::copy(cw_bin(), &cw_copy).unwrap();
    let plugin_dest2 = TempDir::new().unwrap();
    let fail_out = Command::new(&cw_copy)
        .current_dir(repo.path())
        .env("CW_DATA_DIR", data.path())
        .env("PATH", "")
        .args(["plugin", "install", "--target", &plugin_dest2.path().to_string_lossy()])
        .output()
        .unwrap();
    assert!(
        !fail_out.status.success(),
        "A6: plugin install must fail closed when chronoweave-mcp cannot be resolved to absolute path"
    );
    let fail_err = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        fail_err.contains("chronoweave-mcp"),
        "unexpected A6 failure stderr: {fail_err}"
    );
}
