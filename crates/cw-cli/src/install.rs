use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static INSTALL_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

use cw_core::config::CliOverrides;
use cw_core::db::forget_since;
use cw_core::graph::find_workspace;
use serde_json::{json, Map, Value};

use crate::common::{open_workspace_ctx, resolve_workspace_root};

const CLAUDE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "startup|resume|compact"),
    ("PreToolUse", "Bash|Edit|Write|MultiEdit"),
    ("PostToolUse", "Bash|Edit|Write|MultiEdit"),
    ("PostToolUseFailure", "Bash|Edit|Write|MultiEdit"),
    ("PreCompact", ""),
    ("Stop", ""),
];

const AGY_TOOL_MATCHER: &str =
    "run_command|edit_file|write_file|replace_file_content|multi_replace_file_content";

const CURSOR_HOOK_EVENTS: &[&str] = &[
    "beforeShellExecution",
    "afterShellExecution",
    "afterFileEdit",
    "beforeSubmitPrompt",
    "stop",
];

pub fn install_hooks(
    client: &str,
    dry_run: bool,
    global: bool,
    workspace: Option<&Path>,
) -> Result<(), String> {
    if client.eq_ignore_ascii_case("claude-code") {
        return install_claude_hooks(dry_run, global, workspace);
    }
    if client.eq_ignore_ascii_case("antigravity") {
        return install_antigravity_hooks(dry_run, global, workspace);
    }
    if client.eq_ignore_ascii_case("cursor") {
        return install_cursor_hooks(dry_run, global, workspace);
    }
    Err(format!(
        "unsupported hook client `{client}` (supported: claude-code, antigravity, cursor)"
    ))
}

fn install_claude_hooks(
    dry_run: bool,
    global: bool,
    workspace: Option<&Path>,
) -> Result<(), String> {
    let target = resolve_claude_settings_path(global, workspace)?;
    let exe_cmd_prefix = resolve_cw_exe_command(true)?;
    let mut root = read_json_object(&target)?;

    let hooks_obj = ensure_object_field(&mut root, "hooks");
    strip_chronoweave_hooks(hooks_obj);

    for (event, matcher) in CLAUDE_HOOK_EVENTS {
        let cmd = format!("{exe_cmd_prefix} hook claude-code {event}");
        let entry = if matcher.is_empty() {
            json!({
                "hooks": [{
                    "type": "command",
                    "command": cmd,
                    "timeout": 5
                }]
            })
        } else {
            json!({
                "matcher": matcher,
                "hooks": [{
                    "type": "command",
                    "command": cmd,
                    "timeout": 5
                }]
            })
        };

        let arr = ensure_array_field(hooks_obj, event);
        arr.push(entry);
    }

    let pretty = serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
    if dry_run {
        println!("[dry-run] Target: {}", target.display());
        println!("{pretty}");
        return Ok(());
    }

    write_atomic_with_backup(&target, format!("{pretty}\n").as_bytes())?;
    println!("Installed ChronoWeave Claude Code hooks into {}", target.display());
    Ok(())
}

fn install_antigravity_hooks(
    dry_run: bool,
    global: bool,
    workspace: Option<&Path>,
) -> Result<(), String> {
    let target = resolve_antigravity_hooks_path(global, workspace)?;
    let exe_cmd_prefix = resolve_cw_exe_command(false)?;
    let mut root = read_json_object(&target)?;

    let cw_entry = json!({
        "SessionStart": [{
            "type": "command",
            "command": format!("{exe_cmd_prefix} hook antigravity SessionStart"),
            "timeout": 5
        }],
        "PreToolUse": [{
            "matcher": AGY_TOOL_MATCHER,
            "hooks": [{
                "type": "command",
                "command": format!("{exe_cmd_prefix} hook antigravity PreToolUse"),
                "timeout": 5
            }]
        }],
        "PostToolUse": [{
            "matcher": AGY_TOOL_MATCHER,
            "hooks": [{
                "type": "command",
                "command": format!("{exe_cmd_prefix} hook antigravity PostToolUse"),
                "timeout": 5
            }]
        }],
        "Stop": [{
            "type": "command",
            "command": format!("{exe_cmd_prefix} hook antigravity Stop"),
            "timeout": 5
        }]
    });
    root.insert("chronoweave".to_string(), cw_entry);

    let pretty = serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
    if dry_run {
        println!("[dry-run] Target: {}", target.display());
        println!("{pretty}");
        return Ok(());
    }

    write_atomic_with_backup(&target, format!("{pretty}\n").as_bytes())?;
    println!("Installed ChronoWeave Antigravity hooks into {}", target.display());
    Ok(())
}

fn install_cursor_hooks(
    dry_run: bool,
    global: bool,
    workspace: Option<&Path>,
) -> Result<(), String> {
    let target = resolve_cursor_hooks_path(global, workspace)?;
    let exe_cmd_prefix = resolve_cw_exe_command(true)?;
    let mut root = read_json_object(&target)?;

    if !root.contains_key("version") {
        root.insert("version".to_string(), json!(1));
    }
    let hooks_obj = ensure_object_field(&mut root, "hooks");
    strip_cursor_chronoweave_hooks(hooks_obj);

    for event in CURSOR_HOOK_EVENTS {
        let cmd = format!("{exe_cmd_prefix} hook cursor {event}");
        let arr = ensure_array_field(hooks_obj, event);
        arr.push(json!({ "command": cmd }));
    }

    let pretty = serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
    if dry_run {
        println!("[dry-run] Target: {}", target.display());
        println!("{pretty}");
        return Ok(());
    }

    write_atomic_with_backup(&target, format!("{pretty}\n").as_bytes())?;
    println!("Installed ChronoWeave Cursor hooks into {}", target.display());
    Ok(())
}

pub fn uninstall_hooks(
    client: &str,
    global: bool,
    purge_data: bool,
    dry_run: bool,
    workspace: Option<&Path>,
    profile: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<(), String> {
    if client.eq_ignore_ascii_case("all") {
        uninstall_hooks("claude-code", global, false, dry_run, workspace, profile, overrides)?;
        uninstall_hooks("antigravity", global, false, dry_run, workspace, profile, overrides)?;
        uninstall_hooks("cursor", global, false, dry_run, workspace, profile, overrides)?;
        #[cfg(windows)]
        uninstall_hooks("powershell", global, purge_data, dry_run, workspace, profile, overrides)?;
        #[cfg(not(windows))]
        uninstall_hooks("unix-shell", global, purge_data, dry_run, workspace, profile, overrides)?;
        if !dry_run {
            let _ = crate::daemon_ctl::cmd_daemon_stop();
        }
        return Ok(());
    }

    if client.eq_ignore_ascii_case("claude-code") {
        let target = resolve_claude_settings_path(global, workspace)?;
        if target.exists() {
            let mut root = read_json_object(&target)?;
            if let Some(Value::Object(hooks_obj)) = root.get_mut("hooks") {
                strip_chronoweave_hooks(hooks_obj);
                if hooks_obj.is_empty() {
                    root.remove("hooks");
                }
            }
            let pretty =
                serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
            if dry_run {
                println!("[dry-run] Uninstall target: {}", target.display());
                println!("{pretty}");
            } else {
                write_atomic_with_backup(&target, format!("{pretty}\n").as_bytes())?;
                println!("Removed ChronoWeave hooks from {}", target.display());
            }
        } else {
            println!("No Claude Code settings found at {}", target.display());
        }
    } else if client.eq_ignore_ascii_case("antigravity") {
        let target = resolve_antigravity_hooks_path(global, workspace)?;
        if target.exists() {
            let mut root = read_json_object(&target)?;
            root.remove("chronoweave");
            let pretty =
                serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
            if dry_run {
                println!("[dry-run] Uninstall target: {}", target.display());
                println!("{pretty}");
            } else {
                write_atomic_with_backup(&target, format!("{pretty}\n").as_bytes())?;
                println!("Removed ChronoWeave hooks from {}", target.display());
            }
        } else {
            println!("No Antigravity hooks found at {}", target.display());
        }
    } else if client.eq_ignore_ascii_case("cursor") {
        let target = resolve_cursor_hooks_path(global, workspace)?;
        if target.exists() {
            let mut root = read_json_object(&target)?;
            if let Some(Value::Object(hooks_obj)) = root.get_mut("hooks") {
                strip_cursor_chronoweave_hooks(hooks_obj);
                if hooks_obj.is_empty() {
                    root.remove("hooks");
                }
            }
            let pretty =
                serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
            if dry_run {
                println!("[dry-run] Uninstall target: {}", target.display());
                println!("{pretty}");
            } else {
                write_atomic_with_backup(&target, format!("{pretty}\n").as_bytes())?;
                println!("Removed ChronoWeave hooks from {}", target.display());
            }
        } else {
            println!("No Cursor hooks found at {}", target.display());
        }
    } else if client.eq_ignore_ascii_case("powershell") {
        crate::setup_ps::uninstall_powershell_hooks(dry_run, profile)?;
        if !dry_run {
            let _ = crate::daemon_ctl::cmd_daemon_stop();
        }
    } else if client.eq_ignore_ascii_case("unix-shell") {
        crate::setup_unix::uninstall_unix_shell_hooks(None, dry_run, profile)?;
        if !dry_run {
            let _ = crate::daemon_ctl::cmd_daemon_stop();
        }
    } else if let Some(sh) = crate::setup_unix::UnixShell::parse(client) {
        crate::setup_unix::uninstall_unix_shell_hooks(Some(sh), dry_run, profile)?;
        if !dry_run {
            let _ = crate::daemon_ctl::cmd_daemon_stop();
        }
    } else {
        return Err(format!(
            "unsupported hook client `{client}` (supported: claude-code, antigravity, cursor, powershell, bash, zsh, fish, unix-shell, all)"
        ));
    }

    if purge_data && !dry_run {
        let mut ctx = open_workspace_ctx(workspace, overrides)?;
        if let Some(ws) = find_workspace(&ctx.conn, &ctx.norm_root).map_err(|e| e.to_string())? {
            let report = forget_since(&mut ctx.conn, Some(&ctx.cas), ws.id, 0)
                .map_err(|e| format!("purge data failed: {e}"))?;
            let _ = ctx
                .conn
                .execute("DELETE FROM workspaces WHERE id = ?1", rusqlite::params![ws.id]);
            println!(
                "Purged workspace data ({} CAS blobs removed; wal_busy={}).",
                report.deleted_blobs, report.wal_busy
            );
        }
    }

    Ok(())
}

fn resolve_claude_settings_path(global: bool, workspace: Option<&Path>) -> Result<PathBuf, String> {
    if global {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .ok_or_else(|| "could not determine home directory".to_string())?;
        return Ok(home.join(".claude").join("settings.json"));
    }
    let root = resolve_workspace_root(workspace).map_err(|e| format!("workspace error: {e}"))?;
    Ok(root.join(".claude").join("settings.local.json"))
}

fn resolve_antigravity_hooks_path(global: bool, workspace: Option<&Path>) -> Result<PathBuf, String> {
    if global {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .ok_or_else(|| "could not determine home directory".to_string())?;
        return Ok(home.join(".gemini").join("config").join("hooks.json"));
    }
    let root = resolve_workspace_root(workspace).map_err(|e| format!("workspace error: {e}"))?;
    Ok(root.join(".agents").join("hooks.json"))
}

fn resolve_cursor_hooks_path(global: bool, workspace: Option<&Path>) -> Result<PathBuf, String> {
    if global {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .ok_or_else(|| "could not determine home directory".to_string())?;
        return Ok(home.join(".cursor").join("hooks.json"));
    }
    let root = resolve_workspace_root(workspace).map_err(|e| format!("workspace error: {e}"))?;
    Ok(root.join(".cursor").join("hooks.json"))
}

pub(crate) fn resolve_cw_exe_command(forward_slashes: bool) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let simplified = dunce::simplified(&exe);
    let raw = simplified.to_string_lossy();
    let formatted = if forward_slashes {
        raw.replace('\\', "/")
    } else {
        raw.into_owned()
    };
    Ok(format!("\"{formatted}\""))
}

pub(crate) fn read_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(format!("{} must contain a JSON object at top level", path.display())),
        Err(e) => Err(format!("invalid JSON in {}: {e}", path.display())),
    }
}

pub(crate) fn ensure_object_field<'a>(
    map: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    if !matches!(map.get(key), Some(Value::Object(_))) {
        map.insert(key.to_string(), Value::Object(Map::new()));
    }
    match map.get_mut(key) {
        Some(Value::Object(obj)) => obj,
        _ => unreachable!(),
    }
}

fn ensure_array_field<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Vec<Value> {
    if !matches!(map.get(key), Some(Value::Array(_))) {
        map.insert(key.to_string(), Value::Array(Vec::new()));
    }
    match map.get_mut(key) {
        Some(Value::Array(arr)) => arr,
        _ => unreachable!(),
    }
}

fn strip_chronoweave_hooks(hooks_obj: &mut Map<String, Value>) {
    let mut empty_events = Vec::new();
    for (event, val) in hooks_obj.iter_mut() {
        let Some(entries) = val.as_array_mut() else {
            continue;
        };
        entries.retain_mut(|entry| {
            let Some(obj) = entry.as_object_mut() else {
                return true;
            };
            let Some(Value::Array(inner_hooks)) = obj.get_mut("hooks") else {
                return true;
            };
            inner_hooks.retain(|h| !is_chronoweave_hook(h));
            !inner_hooks.is_empty()
        });
        if entries.is_empty() {
            empty_events.push(event.clone());
        }
    }
    for ev in empty_events {
        hooks_obj.remove(&ev);
    }
}

fn is_chronoweave_hook(hook_val: &Value) -> bool {
    hook_val
        .get("command")
        .and_then(|v| v.as_str())
        .is_some_and(|cmd| cmd.contains("hook claude-code"))
}

fn strip_cursor_chronoweave_hooks(hooks_obj: &mut Map<String, Value>) {
    let mut empty_events = Vec::new();
    for (event, val) in hooks_obj.iter_mut() {
        let Some(entries) = val.as_array_mut() else {
            continue;
        };
        entries.retain_mut(|entry| {
            let Some(obj) = entry.as_object_mut() else {
                return true;
            };
            if obj
                .get("command")
                .and_then(|v| v.as_str())
                .is_some_and(|cmd| cmd.contains("hook cursor"))
            {
                return false;
            }
            if let Some(Value::Array(inner_hooks)) = obj.get_mut("hooks") {
                inner_hooks.retain(|h| {
                    !h.get("command")
                        .and_then(|v| v.as_str())
                        .is_some_and(|cmd| cmd.contains("hook cursor"))
                });
                return !inner_hooks.is_empty();
            }
            true
        });
        if entries.is_empty() {
            empty_events.push(event.clone());
        }
    }
    for ev in empty_events {
        hooks_obj.remove(&ev);
    }
}

pub(crate) fn write_atomic_with_backup(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let resolved_cow: std::borrow::Cow<'_, Path> = match fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let real = fs::canonicalize(target).map_err(|e| {
                format!(
                    "refusing to overwrite unresolved symlink {}: {e}",
                    target.display()
                )
            })?;
            std::borrow::Cow::Owned(real)
        }
        _ => std::borrow::Cow::Borrowed(target),
    };
    let write_target = resolved_cow.as_ref();

    let existing_bytes = match fs::read(write_target) {
        Ok(data) => Some(data),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "failed to read existing file {} before backup: {e}",
                write_target.display()
            ));
        }
    };
    if existing_bytes.as_deref() == Some(bytes) {
        return Ok(());
    }

    let parent = write_target
        .parent()
        .ok_or_else(|| format!("invalid target path: {}", write_target.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;

    #[cfg(unix)]
    let orig_perms = fs::metadata(write_target).ok().map(|m| m.permissions());

    if let Some(ref orig_bytes) = existing_bytes {
        let bak_name = format!(
            "{}.bak",
            write_target
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("settings.json")
        );
        let bak_path = parent.join(bak_name);
        // R3: Use symlink_metadata (not exists()) so dangling symlinks are detected and never followed.
        // create_new(true) maps to O_CREAT|O_EXCL, which POSIX guarantees will never follow symlinks.
        if fs::symlink_metadata(&bak_path).is_err() {
            let mut bak_opts = OpenOptions::new();
            bak_opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                bak_opts.mode(0o600);
            }
            match bak_opts.open(&bak_path) {
                Ok(mut bf) => {
                    #[cfg(unix)]
                    if let Some(ref perms) = orig_perms {
                        let _ = bf.set_permissions(perms.clone());
                    }
                    if let Err(e) = bf.write_all(orig_bytes).and_then(|()| bf.sync_all()) {
                        let _ = fs::remove_file(&bak_path);
                        return Err(format!("backup failed: {e}"));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    // Backup file or pre-existing symlink appeared; never overwrite or follow it.
                }
                Err(e) => return Err(format!("backup failed: {e}")),
            }
        }
    }

    let mut attempt = 0u32;
    let tmp_path = loop {
        let seq = INSTALL_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = parent.join(format!(".cw-tmp-{}-{seq}-{nanos}.tmp", std::process::id()));
        // R2: Create temp file strictly as 0600 on Unix and apply original permissions on the open fd
        // BEFORE writing any payload so sensitive 0600 files are never world-readable.
        let mut tmp_opts = OpenOptions::new();
        tmp_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            tmp_opts.mode(0o600);
        }
        match tmp_opts.open(&candidate) {
            Ok(mut f) => {
                #[cfg(unix)]
                if let Some(ref perms) = orig_perms {
                    let _ = f.set_permissions(perms.clone());
                }
                if let Err(e) = f.write_all(bytes) {
                    let _ = fs::remove_file(&candidate);
                    return Err(format!("write temp file failed: {e}"));
                }
                if let Err(e) = f.sync_all() {
                    let _ = fs::remove_file(&candidate);
                    return Err(format!("sync temp file failed: {e}"));
                }
                break candidate;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 8 => {
                attempt += 1;
            }
            Err(e) => return Err(format!("open temp file failed: {e}")),
        }
    };

    fs::rename(&tmp_path, write_target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("atomic rename failed: {e}")
    })
}

#[cfg(all(test, unix))]
mod atomic_write_tests {
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::write_atomic_with_backup;
    use tempfile::TempDir;

    #[test]
    fn new_file_created_0600_and_dangling_bak_symlink_not_followed() {
        let tmp = TempDir::new().unwrap();

        // R2: brand-new file created with restrictive 0600 mode (temp file born 0600).
        let brand_new = tmp.path().join("fresh.json");
        write_atomic_with_backup(&brand_new, b"{\"ok\":true}\n").unwrap();
        let new_mode = fs::metadata(&brand_new).unwrap().permissions().mode() & 0o777;
        assert_eq!(new_mode, 0o600, "R2: newly created file should be 0600, got {new_mode:o}");

        // R2 + R3: existing 0600 file gets a 0600 .bak and keeps 0600.
        let secret = tmp.path().join("secret.rc");
        fs::write(&secret, b"export SECRET=1\n").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic_with_backup(&secret, b"export SECRET=1\n# hook\n").unwrap();
        let secret_mode = fs::metadata(&secret).unwrap().permissions().mode() & 0o777;
        assert_eq!(secret_mode, 0o600, "R2: updated file mode drifted: {secret_mode:o}");
        let bak_mode = fs::metadata(tmp.path().join("secret.rc.bak"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(bak_mode, 0o600, "R2/R3: backup file mode drifted: {bak_mode:o}");

        // R3: dangling .bak symlink must NOT be followed to create its target.
        let victim_dir = TempDir::new().unwrap();
        let victim_target = victim_dir.path().join(".bash_aliases");
        let target = tmp.path().join("settings.local.json");
        let dangling_bak = tmp.path().join("settings.local.json.bak");
        fs::write(&target, b"{\"x\":\"$(evil)\"}\n").unwrap();
        symlink(&victim_target, &dangling_bak).unwrap();

        write_atomic_with_backup(&target, b"{\"x\":\"updated\"}\n").unwrap();
        assert!(
            !victim_target.exists(),
            "R3: write_atomic_with_backup followed dangling .bak symlink and created {}",
            victim_target.display()
        );
        assert!(
            fs::symlink_metadata(&dangling_bak)
                .unwrap()
                .file_type()
                .is_symlink(),
            "R3: dangling .bak symlink should remain untouched"
        );

        // Backlog nit fix: unreadable file (EACCES) must return Err instead of overwriting without .bak.
        let locked = tmp.path().join("locked.json");
        fs::write(&locked, b"{\"keep\":true}\n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&locked).is_err() {
            let err = write_atomic_with_backup(&locked, b"{\"overwrite\":true}\n")
                .expect_err("unreadable target should fail instead of silently dropping .bak");
            assert!(
                err.contains("failed to read existing file"),
                "unexpected error: {err}"
            );
            assert!(!tmp.path().join("locked.json.bak").exists());
        }
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o600));
    }
}

#[cfg(test)]
mod cross_platform_atomic_tests {
    use super::write_atomic_with_backup;
    use tempfile::TempDir;

    #[test]
    fn write_atomic_errors_when_target_is_a_directory() {
        let tmp = TempDir::new().unwrap();
        let dir_target = tmp.path().join("already_a_dir");
        std::fs::create_dir_all(&dir_target).unwrap();
        let err = write_atomic_with_backup(&dir_target, b"hello")
            .expect_err("directory target must error rather than overwrite without backup");
        assert!(
            err.contains("failed to read existing file"),
            "unexpected error: {err}"
        );
    }
}
