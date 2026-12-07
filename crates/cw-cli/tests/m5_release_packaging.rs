use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

fn cw_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cw")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn cw_version_matches_cargo_pkg_version() {
    let out = Command::new(cw_bin())
        .arg("version")
        .output()
        .expect("run cw version");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected = format!("cw {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(stdout.trim(), expected);
}

#[test]
fn release_workflow_pins_all_actions_to_full_shas_and_least_privilege() {
    let root = repo_root();
    let wf_path = root.join(".github").join("workflows").join("release.yml");
    let wf = fs::read_to_string(&wf_path).expect("read release.yml");

    assert!(
        wf.contains("permissions:\n  contents: read")
            || wf.contains("permissions:\r\n  contents: read"),
        "release.yml must declare top-level contents: read"
    );
    assert!(wf.contains("SHA256SUMS.txt"), "release.yml must generate SHA256SUMS.txt");
    assert!(wf.contains("ubuntu-22.04"), "release.yml must build on ubuntu-22.04 for glibc compat");
    assert!(wf.contains("+crt-static"), "release.yml must link msvc CRT statically");
    assert!(wf.contains("verify:"), "release.yml must run clippy + test verify job");
    assert!(wf.contains("needs: verify"), "release build must depend on verify");
    assert!(wf.contains("GLIBC_2.35"), "release.yml must verify Linux glibc <= 2.35");
    assert!(!wf.contains("rust-cache"), "release builds must not depend on mutable CI cache");
    assert!(
        wf.contains("INPUT_TAG: ${{ inputs.tag }}"),
        "release.yml must pass inputs.tag via env instead of direct shell interpolation"
    );
    assert!(wf.contains("x86_64-pc-windows-msvc"));
    assert!(wf.contains("x86_64-unknown-linux-gnu"));
    assert!(wf.contains("aarch64-apple-darwin"));
    assert!(wf.contains("x86_64-apple-darwin"));

    let mut uses_count = 0usize;
    for line in wf.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("uses:")
            .or_else(|| trimmed.strip_prefix("- uses:"))
        {
            uses_count += 1;
            let spec = rest.split_whitespace().next().unwrap_or("");
            let (_, sha) = spec
                .split_once('@')
                .unwrap_or_else(|| panic!("action missing @sha pin: {spec}"));
            assert!(
                sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()),
                "release.yml action must be pinned to a 40-char SHA, got `{spec}`"
            );
        }
    }
    assert!(uses_count >= 6, "expected at least 6 pinned actions in release.yml");
}

#[cfg(windows)]
#[test]
fn windows_install_ps1_verifies_sha256_installs_and_rejects_tampered_checksum() {
    let root = repo_root();
    let script = root.join("scripts").join("install.ps1");
    assert!(script.exists(), "scripts/install.ps1 missing");

    let stage = TempDir::new().unwrap();
    let dist = TempDir::new().unwrap();
    let install_dir = TempDir::new().unwrap();
    let isolated_data = TempDir::new().unwrap();
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let archive_name = format!("chronoweave-{version}-x86_64-pc-windows-msvc.zip");
    let archive_path = dist.path().join(&archive_name);

    // Stage real cw.exe + stub companion binaries + docs.
    fs::copy(cw_bin(), stage.path().join("cw.exe")).unwrap();
    fs::write(stage.path().join("chronoweave-daemon.exe"), b"stub-daemon").unwrap();
    fs::write(stage.path().join("chronoweave-mcp.exe"), b"stub-mcp").unwrap();
    fs::write(stage.path().join("README.md"), b"# ChronoWeave\n").unwrap();
    fs::write(stage.path().join("NOTICE"), b"MIT\n").unwrap();

    // Create zip archive + SHA256 using native .NET APIs (immune to pwsh->powershell
    // PSModulePath mismatches on CI), then write SHA256SUMS.txt directly from Rust.
    let stage_ps = stage.path().to_string_lossy().replace('\'', "''");
    let archive_ps = archive_path.to_string_lossy().replace('\'', "''");
    let pack_cmd = format!(
        "Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::CreateFromDirectory('{stage_ps}', '{archive_ps}'); $sha = [System.Security.Cryptography.SHA256]::Create(); $fs = [System.IO.File]::OpenRead('{archive_ps}'); try {{ [System.BitConverter]::ToString($sha.ComputeHash($fs)).Replace('-', '').ToLowerInvariant() }} finally {{ $fs.Dispose(); $sha.Dispose() }}"
    );
    let pack = Command::new("powershell")
        .args(["-NoProfile", "-Command", &pack_cmd])
        .output()
        .expect("pack zip");
    assert!(
        pack.status.success(),
        "Compress-Archive failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&pack.stdout),
        String::from_utf8_lossy(&pack.stderr)
    );
    let hash = String::from_utf8_lossy(&pack.stdout).trim().to_string();
    assert!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected 64-char SHA256 hex digest from PowerShell, got: {hash:?} (stderr={})",
        String::from_utf8_lossy(&pack.stderr)
    );
    fs::write(
        dist.path().join("SHA256SUMS.txt"),
        format!("{hash}  {archive_name}\n"),
    )
    .unwrap();

    // 1. Valid checksum: install.ps1 must succeed and installed cw.exe must report exact version.
    let ok_out = Command::new("powershell")
        .env("CW_DATA_DIR", isolated_data.path())
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script.to_string_lossy(),
            "-Version",
            &version,
            "-FromDir",
            &dist.path().to_string_lossy(),
            "-InstallDir",
            &install_dir.path().to_string_lossy(),
            "-NoPathUpdate",
        ])
        .output()
        .expect("run install.ps1");
    assert!(
        ok_out.status.success(),
        "install.ps1 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let installed_cw = install_dir.path().join("cw.exe");
    assert!(installed_cw.exists());
    assert!(install_dir.path().join("chronoweave-daemon.exe").exists());
    assert!(install_dir.path().join("chronoweave-mcp.exe").exists());

    let ver_out = Command::new(&installed_cw)
        .arg("version")
        .output()
        .expect("run installed cw.exe version");
    assert!(ver_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&ver_out.stdout).trim(),
        format!("cw {}", env!("CARGO_PKG_VERSION"))
    );

    // 2. Tampered checksum: install.ps1 must fail closed and NOT install into fresh target dir.
    let bad_dir = TempDir::new().unwrap();
    fs::write(
        dist.path().join("SHA256SUMS.txt"),
        format!("{}  {archive_name}\n", "0".repeat(64)),
    )
    .unwrap();
    let bad_out = Command::new("powershell")
        .env("CW_DATA_DIR", isolated_data.path())
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script.to_string_lossy(),
            "-Version",
            &version,
            "-FromDir",
            &dist.path().to_string_lossy(),
            "-InstallDir",
            &bad_dir.path().to_string_lossy(),
            "-NoPathUpdate",
        ])
        .output()
        .expect("run tampered install.ps1");
    assert!(!bad_out.status.success(), "tampered checksum must fail closed");
    assert!(
        !bad_dir.path().join("cw.exe").exists(),
        "tampered archive must not install cw.exe"
    );

    // 3. Upgrade while chronoweave-mcp.exe is actively locked by a running process (e.g., Claude Code),
    // with isolated CW_DATA_DIR (R3), unrelated .old file preserved (R2), and stopped daemon staying stopped (R1).
    let lock_dir = TempDir::new().unwrap();
    let locked_mcp = lock_dir.path().join("chronoweave-mcp.exe");
    let unrelated_old = lock_dir.path().join("notes.old.txt");
    fs::copy(cw_bin(), &locked_mcp).unwrap();
    fs::copy(cw_bin(), lock_dir.path().join("cw.exe")).unwrap();
    fs::write(lock_dir.path().join("chronoweave-daemon.exe"), b"old-daemon").unwrap();
    fs::write(&unrelated_old, b"keep me").unwrap();

    // `cw.exe hook claude-code PreToolUse` blocks reading stdin until EOF/kill, holding a real Windows image lock.
    let mut lock_child = Command::new(&locked_mcp)
        .env("CW_DATA_DIR", isolated_data.path())
        .args(["hook", "claude-code", "PreToolUse"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn locked mcp dummy");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(
        lock_child.try_wait().unwrap().is_none(),
        "locked dummy process must stay alive during upgrade test"
    );

    // Re-pack valid zip + checksum for the locked upgrade check.
    fs::write(
        dist.path().join("SHA256SUMS.txt"),
        format!("{hash}  {archive_name}\n"),
    )
    .unwrap();
    let upg_out = Command::new("powershell")
        .env("CW_DATA_DIR", isolated_data.path())
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script.to_string_lossy(),
            "-Version",
            &version,
            "-FromDir",
            &dist.path().to_string_lossy(),
            "-InstallDir",
            &lock_dir.path().to_string_lossy(),
            "-NoPathUpdate",
        ])
        .output()
        .expect("run upgrade install.ps1 with locked mcp");

    assert!(
        lock_child.try_wait().unwrap().is_none(),
        "locked dummy process must remain alive through install.ps1"
    );
    let _ = lock_child.kill();
    let _ = lock_child.wait();

    let upg_stdout = String::from_utf8_lossy(&upg_out.stdout);
    assert!(
        upg_out.status.success(),
        "install.ps1 must handle locked chronoweave-mcp.exe cleanly:\nstdout={upg_stdout}\nstderr={}",
        String::from_utf8_lossy(&upg_out.stderr)
    );
    assert!(
        !upg_stdout.contains("Restarted ChronoWeave background daemon"),
        "stopped daemon must NOT be auto-started on upgrade: {upg_stdout}"
    );
    assert!(
        unrelated_old.exists(),
        "R2: unrelated *.old.txt file in InstallDir must never be deleted"
    );
    let status_after = Command::new(lock_dir.path().join("cw.exe"))
        .env("CW_DATA_DIR", isolated_data.path())
        .args(["daemon", "status"])
        .output()
        .expect("check isolated daemon status");
    assert!(
        String::from_utf8_lossy(&status_after.stdout).contains("status=stopped"),
        "isolated daemon must stay stopped: {}",
        String::from_utf8_lossy(&status_after.stdout)
    );
    assert_eq!(
        fs::read(&locked_mcp).unwrap(),
        b"stub-mcp",
        "chronoweave-mcp.exe must be replaced with the new release binary"
    );
    assert_eq!(
        fs::read(lock_dir.path().join("chronoweave-daemon.exe")).unwrap(),
        b"stub-daemon",
        "chronoweave-daemon.exe must also be upgraded"
    );
    assert!(
        lock_dir.path().join("chronoweave-mcp.exe.old").exists(),
        "locked old binary must be renamed to .old"
    );
}

#[cfg(unix)]
#[test]
fn unix_install_sh_verifies_sha256_installs_and_rejects_tampered_checksum() {
    let root = repo_root();
    let script = root.join("scripts").join("install.sh");
    assert!(script.exists(), "scripts/install.sh missing");

    let target = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "aarch64-apple-darwin"
        } else {
            "x86_64-apple-darwin"
        }
    } else {
        "x86_64-unknown-linux-gnu"
    };

    let stage = TempDir::new().unwrap();
    let dist = TempDir::new().unwrap();
    let install_dir = TempDir::new().unwrap();
    let isolated_data = TempDir::new().unwrap();
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let archive_name = format!("chronoweave-{version}-{target}.tar.gz");
    let archive_path = dist.path().join(&archive_name);

    fs::copy(cw_bin(), stage.path().join("cw")).unwrap();
    fs::write(stage.path().join("chronoweave-daemon"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(stage.path().join("chronoweave-mcp"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::write(stage.path().join("README.md"), b"# ChronoWeave\n").unwrap();
    fs::write(stage.path().join("NOTICE"), b"MIT\n").unwrap();

    let tar_out = Command::new("tar")
        .args([
            "-C",
            &stage.path().to_string_lossy(),
            "-czf",
            &archive_path.to_string_lossy(),
            "cw",
            "chronoweave-daemon",
            "chronoweave-mcp",
            "README.md",
            "NOTICE",
        ])
        .output()
        .expect("tar archive");
    assert!(tar_out.status.success());

    let sha_out = if cfg!(target_os = "macos") {
        Command::new("shasum")
            .args(["-a", "256", &archive_path.to_string_lossy()])
            .output()
            .expect("shasum")
    } else {
        Command::new("sha256sum")
            .arg(&archive_path)
            .output()
            .expect("sha256sum")
    };
    assert!(sha_out.status.success());
    let sha_hex = String::from_utf8_lossy(&sha_out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    fs::write(
        dist.path().join("SHA256SUMS.txt"),
        format!("{sha_hex}  {archive_name}\n"),
    )
    .unwrap();

    // 1. Valid checksum: install.sh succeeds and installed cw outputs exact version.
    let ok_out = Command::new("sh")
        .env("CW_DATA_DIR", isolated_data.path())
        .args([
            &script.to_string_lossy(),
            "--version",
            &version,
            "--from-dir",
            &dist.path().to_string_lossy(),
            "--install-dir",
            &install_dir.path().to_string_lossy(),
        ])
        .output()
        .expect("run install.sh");
    assert!(
        ok_out.status.success(),
        "install.sh failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let installed_cw = install_dir.path().join("cw");
    assert!(installed_cw.exists());
    assert!(install_dir.path().join("chronoweave-daemon").exists());
    assert!(install_dir.path().join("chronoweave-mcp").exists());

    let ver_out = Command::new(&installed_cw)
        .arg("version")
        .output()
        .expect("run installed cw version");
    assert!(ver_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&ver_out.stdout).trim(),
        format!("cw {}", env!("CARGO_PKG_VERSION"))
    );

    // 2. Re-install over existing cw with stopped daemon must NOT auto-start daemon (R1).
    let upg_out = Command::new("sh")
        .env("CW_DATA_DIR", isolated_data.path())
        .args([
            &script.to_string_lossy(),
            "--version",
            &version,
            "--from-dir",
            &dist.path().to_string_lossy(),
            "--install-dir",
            &install_dir.path().to_string_lossy(),
        ])
        .output()
        .expect("re-run install.sh");
    assert!(upg_out.status.success());
    let upg_stdout = String::from_utf8_lossy(&upg_out.stdout);
    assert!(
        !upg_stdout.contains("Restarted ChronoWeave background daemon"),
        "stopped daemon must NOT auto-start on Unix upgrade: {upg_stdout}"
    );

    // 3. Tampered checksum: install.sh must fail closed.
    let bad_dir = TempDir::new().unwrap();
    fs::write(
        dist.path().join("SHA256SUMS.txt"),
        format!("{}  {archive_name}\n", "0".repeat(64)),
    )
    .unwrap();
    let bad_out = Command::new("sh")
        .env("CW_DATA_DIR", isolated_data.path())
        .args([
            &script.to_string_lossy(),
            "--version",
            &version,
            "--from-dir",
            &dist.path().to_string_lossy(),
            "--install-dir",
            &bad_dir.path().to_string_lossy(),
        ])
        .output()
        .expect("run tampered install.sh");
    assert!(!bad_out.status.success(), "tampered checksum must fail closed");
    assert!(!bad_dir.path().join("cw").exists());
}
