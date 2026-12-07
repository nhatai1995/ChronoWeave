use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use tempfile::TempDir;

fn cw_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cw")
}

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "dev@example.com"][..],
        &["config", "user.name", "Dev"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
    }
}

fn run_cw(cwd: &Path, data_dir: &Path, args: &[&str]) -> Output {
    Command::new(cw_bin())
        .current_dir(cwd)
        .env("CW_DATA_DIR", data_dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

#[test]
fn mcp_install_supports_generic_dry_run_and_idempotent_claude_code_merge() {
    let data_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    init_temp_git_repo(repo_tmp.path());

    let repo = repo_tmp.path();
    let data_dir = data_tmp.path();

    // 1. generic-json prints valid snippet without touching disk
    let gen_out = run_cw(repo, data_dir, &["mcp", "install", "--client", "generic-json"]);
    assert!(gen_out.status.success());
    let gen_val: Value = serde_json::from_slice(&gen_out.stdout).unwrap();
    let mcp_cmd = gen_val["mcpServers"]["chronoweave"]["command"]
        .as_str()
        .unwrap();
    assert!(
        Path::new(mcp_cmd).is_absolute(),
        "A6: cw mcp install must resolve an absolute chronoweave-mcp path, got `{mcp_cmd}`"
    );

    // 2. claude-code --dry-run does not create .mcp.json
    let dry_out = run_cw(
        repo,
        data_dir,
        &["mcp", "install", "--client", "claude-code", "--dry-run"],
    );
    assert!(dry_out.status.success());
    assert!(String::from_utf8_lossy(&dry_out.stdout).contains("chronoweave"));
    assert!(!repo.join(".mcp.json").exists());

    // 3. Real install preserves existing "other-mcp", writes .bak, and stays idempotent
    let mcp_json = repo.join(".mcp.json");
    fs::write(
        &mcp_json,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "other-mcp": { "command": "npx", "args": ["-y", "other"] }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    assert!(run_cw(repo, data_dir, &["mcp", "install", "--client", "claude-code"]).status.success());
    let bak_path = repo.join(".mcp.json.bak");
    assert!(bak_path.exists());
    let orig_bak = fs::read_to_string(&bak_path).unwrap();

    // Modify .mcp.json and re-install: original .bak must NOT be overwritten (M4)
    let mut tmp_val: Value = serde_json::from_str(&fs::read_to_string(&mcp_json).unwrap()).unwrap();
    tmp_val["extraNote"] = json!("user-edit");
    fs::write(&mcp_json, serde_json::to_string_pretty(&tmp_val).unwrap()).unwrap();
    assert!(run_cw(repo, data_dir, &["mcp", "install", "--client", "claude-code"]).status.success());
    assert_eq!(fs::read_to_string(&bak_path).unwrap(), orig_bak);

    let merged: Value = serde_json::from_str(&fs::read_to_string(&mcp_json).unwrap()).unwrap();
    assert_eq!(merged["mcpServers"]["other-mcp"]["command"], "npx");
    assert!(merged["mcpServers"]["chronoweave"]["command"].is_string());
    assert_eq!(merged["mcpServers"]["chronoweave"]["args"][0], "--workspace");
}

#[test]
fn mcp_install_codex_writes_toml_with_backup_and_preserves_existing_keys() {
    let data_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let codex_home = TempDir::new().unwrap();
    init_temp_git_repo(repo_tmp.path());

    let cfg_path = codex_home.path().join("config.toml");
    let seed = "model = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = \"npx\"\nargs = [\"-y\", \"other\"]\n";
    fs::write(&cfg_path, seed).unwrap();

    // 1. --dry-run must not modify config.toml or create .bak
    let dry_out = Command::new(cw_bin())
        .current_dir(repo_tmp.path())
        .env("CW_DATA_DIR", data_tmp.path())
        .env("CODEX_HOME", codex_home.path())
        .args(["mcp", "install", "--client", "codex", "--dry-run", "--allow-bare-mcp"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        dry_out.status.success(),
        "{}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    assert!(String::from_utf8_lossy(&dry_out.stdout).contains("mcp_servers.chronoweave"));
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), seed);
    assert!(!codex_home.path().join("config.toml.bak").exists());

    // 2. Real install preserves model + [mcp_servers.other], creates .bak, and writes [mcp_servers.chronoweave]
    let real_out = Command::new(cw_bin())
        .current_dir(repo_tmp.path())
        .env("CW_DATA_DIR", data_tmp.path())
        .env("CODEX_HOME", codex_home.path())
        .args(["mcp", "install", "--client", "codex", "--allow-bare-mcp"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        real_out.status.success(),
        "{}",
        String::from_utf8_lossy(&real_out.stderr)
    );

    let bak_path = codex_home.path().join("config.toml.bak");
    assert!(bak_path.exists());
    assert_eq!(fs::read_to_string(&bak_path).unwrap(), seed);

    let updated = fs::read_to_string(&cfg_path).unwrap();
    assert!(updated.contains("model = \"gpt-5\""), "{updated}");
    assert!(updated.contains("[mcp_servers.other]"), "{updated}");
    assert!(updated.contains("[mcp_servers.chronoweave]"), "{updated}");
    assert!(updated.contains("chronoweave-mcp"), "{updated}");
}
