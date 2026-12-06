use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    "__pycache__",
    ".venv",
];

/// Returns `true` if `rel_path` points to a sensitive credential or key file
/// that must never enter the CAS.
pub fn is_sensitive_path(rel_path: &str) -> bool {
    let parts: Vec<String> = rel_path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let Some(filename) = parts.last() else {
        return false;
    };

    if is_env_secret_filename(filename) {
        return true;
    }

    if [".pem", ".key", ".pfx", ".p12", ".jks", ".keystore", ".secret"]
        .iter()
        .any(|ext| filename.ends_with(ext))
    {
        return true;
    }

    if filename.starts_with("id_rsa")
        || filename.starts_with("id_ed25519")
        || filename.starts_with("id_ecdsa")
        || filename.starts_with("id_dsa")
    {
        return true;
    }

    if matches!(
        filename.as_str(),
        ".npmrc"
            | ".pypirc"
            | ".netrc"
            | "_netrc"
            | ".git-credentials"
            | "credentials"
            | "secrets"
    ) || filename.starts_with("credentials.")
        || filename.starts_with("secrets.")
    {
        return true;
    }

    parts.len() >= 2 && parts[parts.len() - 2] == ".docker" && filename == "config.json"
}

fn is_env_secret_filename(filename: &str) -> bool {
    if matches!(
        filename,
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    ) {
        return false;
    }
    filename == ".env"
        || filename == ".envrc"
        || filename.starts_with(".env.")
        || filename.starts_with(".env-")
        || filename.starts_with(".env_")
}

/// Returns `true` if any component of `rel_path` belongs to an ignored build/VCS directory.
pub fn is_ignored_dir_path(rel_path: &str) -> bool {
    rel_path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .any(|seg| {
            let low = seg.to_ascii_lowercase();
            IGNORED_DIRS.iter().any(|d| *d == low)
        })
}

/// Sniffs NUL bytes (including UTF-16) and validates UTF-8.
pub fn is_binary_or_non_utf8(bytes: &[u8]) -> bool {
    let sniff_len = bytes.len().min(8192);
    if bytes[..sniff_len].contains(&0u8) {
        return true;
    }
    std::str::from_utf8(bytes).is_err()
}

/// Private Content-Addressable Storage backed by BLAKE3 hashes and zstd compression.
#[derive(Debug, Clone)]
pub struct CasStore {
    root: PathBuf,
    max_file_bytes: usize,
}

impl CasStore {
    pub fn new(root: impl Into<PathBuf>, max_file_bytes: usize) -> Self {
        Self {
            root: root.into(),
            max_file_bytes,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn max_file_bytes(&self) -> usize {
        self.max_file_bytes
    }

    pub fn validate_hash(hash: &str) -> io::Result<()> {
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid BLAKE3 hash: {hash}"),
            ));
        }
        Ok(())
    }

    fn blob_path(&self, hash: &str) -> io::Result<PathBuf> {
        Self::validate_hash(hash)?;
        Ok(self.root.join(&hash[0..2]).join(format!("{hash}.zst")))
    }

    /// Stores `bytes` losslessly if `rel_path` passes denylist, size, and UTF-8 checks.
    /// Returns `Ok(None)` when the file is excluded by policy.
    pub fn put_bytes(&self, rel_path: &str, bytes: &[u8]) -> io::Result<Option<String>> {
        if is_sensitive_path(rel_path)
            || is_ignored_dir_path(rel_path)
            || bytes.len() > self.max_file_bytes
            || is_binary_or_non_utf8(bytes)
        {
            return Ok(None);
        }

        let hash = blake3::hash(bytes).to_hex().to_string();
        let dest = self.blob_path(&hash)?;
        if dest.exists() {
            // Refresh mtime on dedup hit so concurrent GC orphan sweep respects active reuse.
            if let Ok(file) = OpenOptions::new().write(true).open(&dest) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
            return Ok(Some(hash));
        }

        let parent = dest.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent)?;

        let compressed = zstd::stream::encode_all(bytes, 3)?;
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".tmp-{hash}-{}-{seq}", std::process::id()));

        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(&compressed)?;
            file.sync_all()?;
        }

        if let Err(err) = retry_sharing_violation(|| fs::rename(&tmp_path, &dest)) {
            let _ = retry_sharing_violation(|| fs::remove_file(&tmp_path));
            if dest.exists() {
                return Ok(Some(hash));
            }
            return Err(err);
        }

        Ok(Some(hash))
    }

    /// Reads and verifies a stored blob by its BLAKE3 hash.
    pub fn get_bytes(&self, hash: &str) -> io::Result<Option<Vec<u8>>> {
        let path = self.blob_path(hash)?;
        if !path.exists() {
            return Ok(None);
        }
        let compressed = retry_sharing_violation(|| fs::read(&path))?;
        let decompressed = zstd::stream::decode_all(&compressed[..])?;
        let actual = blake3::hash(&decompressed).to_hex().to_string();
        if actual != hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CAS integrity mismatch for {hash}"),
            ));
        }
        Ok(Some(decompressed))
    }

    /// Deletes a blob from CAS. Returns `true` if a file was removed.
    pub fn delete_blob(&self, hash: &str) -> io::Result<bool> {
        let path = self.blob_path(hash)?;
        match retry_sharing_violation(|| fs::remove_file(&path)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Reads a file from disk with retry on transient Windows sharing violations.
    pub fn blob_size_bytes(&self, hash: &str) -> io::Result<Option<u64>> {
        let path = self.blob_path(hash)?;
        match fs::metadata(&path) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Lists all valid `.zst` blobs stored in CAS along with their on-disk sizes and modified times.
    pub fn list_blobs_with_sizes(&self) -> io::Result<Vec<(String, u64, std::time::SystemTime)>> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let mut blobs = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            for sub in fs::read_dir(&path)? {
                let sub = sub?;
                let sub_path = sub.path();
                if !sub_path.is_file() {
                    continue;
                }
                let Some(file_name) = sub_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if file_name.starts_with(".tmp-") {
                    continue;
                }
                let Some(stem) = file_name.strip_suffix(".zst") else {
                    continue;
                };
                if Self::validate_hash(stem).is_err() {
                    continue;
                }
                let meta = sub.metadata()?;
                let mtime = meta
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                blobs.push((stem.to_string(), meta.len(), mtime));
            }
        }
        Ok(blobs)
    }

    /// Computes total disk usage of stored `.zst` blobs in bytes.
    pub fn total_size_bytes(&self) -> io::Result<u64> {
        if !self.root.exists() {
            return Ok(0);
        }
        let mut total = 0u64;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                for sub in fs::read_dir(&path)? {
                    let sub = sub?;
                    if sub.path().is_file() {
                        total = total.saturating_add(sub.metadata()?.len());
                    }
                }
            } else if path.is_file() {
                total = total.saturating_add(entry.metadata()?.len());
            }
        }
        Ok(total)
    }
}

/// Reads an arbitrary file from disk while retrying transient Windows sharing violations.
pub fn read_file_with_retry(path: &Path) -> io::Result<Vec<u8>> {
    retry_sharing_violation(|| fs::read(path))
}

pub(crate) fn retry_sharing_violation<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const BACKOFF_MS: [u64; 3] = [50, 100, 150];
    for (idx, &delay) in BACKOFF_MS.iter().enumerate() {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if is_transient_sharing_err(&err) && idx < BACKOFF_MS.len() => {
                std::thread::sleep(Duration::from_millis(delay));
            }
            Err(err) => return Err(err),
        }
    }
    op()
}

fn is_transient_sharing_err(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        // 32 = ERROR_SHARING_VIOLATION, 33 = ERROR_LOCK_VIOLATION, 5 = ERROR_ACCESS_DENIED
        matches!(err.raw_os_error(), Some(32 | 33 | 5))
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}
