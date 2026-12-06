use std::io;
use std::path::Path;
use std::process::Command;

/// Canonicalizes a path without Windows `\\?\` verbatim prefixes and case-folds on Windows.
pub fn normalize_path(path: &Path) -> io::Result<String> {
    let canonical = dunce::canonicalize(path)?;
    let normalized = canonical.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        Ok(normalized.to_lowercase())
    }
    #[cfg(not(windows))]
    {
        Ok(normalized)
    }
}

/// Reads the `HEAD` blob of `rel_path` with Git working-tree filters applied
/// (e.g. `core.autocrlf`), returning `Ok(None)` if the path does not exist at `HEAD`.
pub fn read_head_baseline_filtered(
    repo_root: &Path,
    rel_path: &str,
) -> io::Result<Option<Vec<u8>>> {
    let git_rel = rel_path.replace('\\', "/");
    let spec = format!("HEAD:{git_rel}");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--filters", &spec])
        .output()?;

    if output.status.success() {
        return Ok(Some(output.stdout));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let missing_in_head = stderr.contains("does not exist in 'HEAD'")
        || stderr.contains("exists on disk, but not in 'HEAD'")
        || stderr.contains("Not a valid object name HEAD")
        || stderr.contains("Not a valid object name")
        || stderr.contains("bad file");

    if missing_in_head {
        Ok(None)
    } else {
        Err(io::Error::new(
            io::ErrorKind::Other,
            format!("git cat-file --filters failed: {}", stderr.trim()),
        ))
    }
}
