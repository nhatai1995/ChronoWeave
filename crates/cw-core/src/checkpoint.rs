use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::cas::{
    is_binary_or_non_utf8, is_ignored_dir_path, is_sensitive_path, read_file_with_retry,
    retry_sharing_violation, CasStore,
};
use crate::db::{normalize_rel_path, with_immediate_tx};
use crate::git::{
    current_branch, git_dirty_files, is_cwignored, is_gitignored, read_cwignore,
    read_gitignore_rules, read_head_baseline_filtered, resolve_safe_workspace_rel_path, DirtyKind,
};
use crate::graph::capture_file_revision_with_kind;

pub const MAX_CHECKPOINT_ENTRIES: usize = 2_000;
pub const MAX_CHECKPOINT_TOTAL_BYTES: u64 = 100 * 1024 * 1024;

static CP_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointEntry {
    pub rel_path: String,
    pub blob_hash: Option<String>,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointManifest {
    pub version: u32,
    pub branch: Option<String>,
    pub entries: Vec<CheckpointEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSummary {
    pub id: i64,
    pub label: String,
    pub manifest_hash: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCheckpointReport {
    pub id: i64,
    pub label: String,
    pub manifest_hash: String,
    pub file_count: usize,
    pub skipped_files: usize,
    pub cap_exceeded: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackOptions {
    pub dry_run: bool,
    pub force: bool,
    pub create_safety_checkpoint: bool,
}

impl Default for RollbackOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            force: false,
            create_safety_checkpoint: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackReport {
    pub checkpoint_id: i64,
    pub label: String,
    pub safety_checkpoint_id: Option<i64>,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub reset_to_head_files: Vec<String>,
    pub untouched_untracked_files: Vec<String>,
    pub untouched_skipped_files: Vec<String>,
    pub dry_run: bool,
}

/// Captures all current working-tree dirty files losslessly into Private CAS and records
/// an entry in the `checkpoints` table. Binary/non-UTF8/oversized dirty files are explicitly
/// recorded with `kind = "skipped"` so rollback will not overwrite or delete them.
pub fn create_checkpoint(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    label: &str,
    now_ms: i64,
) -> io::Result<CreateCheckpointReport> {
    create_checkpoint_with_limits(
        conn,
        cas,
        workspace_id,
        workspace_root,
        label,
        now_ms,
        MAX_CHECKPOINT_ENTRIES,
        MAX_CHECKPOINT_TOTAL_BYTES,
    )
}

/// Same as `create_checkpoint`, allowing custom entry and byte safety caps for testing.
#[allow(clippy::too_many_arguments)]
pub fn create_checkpoint_with_limits(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    label: &str,
    now_ms: i64,
    max_entries: usize,
    max_total_bytes: u64,
) -> io::Result<CreateCheckpointReport> {
    let dirty = git_dirty_files(workspace_root).unwrap_or_default();
    let cwignore = read_cwignore(workspace_root);
    let gitignore = read_gitignore_rules(workspace_root);

    let mut entries_map: BTreeMap<String, CheckpointEntry> = BTreeMap::new();
    let mut skipped_files = 0usize;
    let mut captured_entries = 0usize;
    let mut captured_bytes = 0u64;
    let mut cap_exceeded = false;

    for item in dirty {
        if is_sensitive_path(&item.rel_path)
            || is_ignored_dir_path(&item.rel_path)
            || is_cwignored(&item.rel_path, &cwignore)
            || is_gitignored(&item.rel_path, &gitignore)
        {
            continue;
        }
        let Some(norm) = resolve_safe_workspace_rel_path(workspace_root, &item.rel_path) else {
            continue;
        };
        if is_sensitive_path(&norm)
            || is_ignored_dir_path(&norm)
            || is_cwignored(&norm, &cwignore)
            || is_gitignored(&norm, &gitignore)
        {
            continue;
        }

        let disk_path = workspace_root.join(&norm);
        let meta = match fs::metadata(&disk_path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                entries_map.insert(
                    norm.clone(),
                    CheckpointEntry {
                        rel_path: norm,
                        blob_hash: None,
                        kind: "deleted".to_string(),
                    },
                );
                continue;
            }
            Err(e) => return Err(e),
        };
        if meta.is_dir() {
            continue;
        }
        // Check entry/byte caps BEFORE reading large files into RAM.
        let est_next_bytes = captured_bytes.saturating_add(meta.len());
        if captured_entries >= max_entries || est_next_bytes > max_total_bytes {
            cap_exceeded = true;
            skipped_files += 1;
            entries_map.insert(
                norm.clone(),
                CheckpointEntry {
                    rel_path: norm,
                    blob_hash: None,
                    kind: "skipped".to_string(),
                },
            );
            continue;
        }

        match read_file_with_retry(&disk_path) {
            Ok(bytes) => {
                let next_bytes = captured_bytes.saturating_add(bytes.len() as u64);
                if captured_entries >= max_entries || next_bytes > max_total_bytes {
                    cap_exceeded = true;
                    skipped_files += 1;
                    entries_map.insert(
                        norm.clone(),
                        CheckpointEntry {
                            rel_path: norm,
                            blob_hash: None,
                            kind: "skipped".to_string(),
                        },
                    );
                    continue;
                }
                match cas.put_bytes(&norm, &bytes)? {
                    Some(hash) => {
                        captured_entries += 1;
                        captured_bytes = next_bytes;
                        let kind = match item.kind {
                            DirtyKind::Added | DirtyKind::Untracked => "added",
                            DirtyKind::Modified | DirtyKind::Deleted => "modified",
                        };
                        entries_map.insert(
                            norm.clone(),
                            CheckpointEntry {
                                rel_path: norm,
                                blob_hash: Some(hash),
                                kind: kind.to_string(),
                            },
                        );
                    }
                    None => {
                        skipped_files += 1;
                        entries_map.insert(
                            norm.clone(),
                            CheckpointEntry {
                                rel_path: norm,
                                blob_hash: None,
                                kind: "skipped".to_string(),
                            },
                        );
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                entries_map.insert(
                    norm.clone(),
                    CheckpointEntry {
                        rel_path: norm,
                        blob_hash: None,
                        kind: "deleted".to_string(),
                    },
                );
            }
            Err(e) => return Err(e),
        }
    }

    let entries: Vec<CheckpointEntry> = entries_map.into_values().collect();
    let file_count = entries.iter().filter(|e| e.kind != "skipped").count();
    let manifest = CheckpointManifest {
        version: 1,
        branch: current_branch(workspace_root),
        entries,
    };
    let manifest_json = serde_json::to_string(&manifest).map_err(io::Error::other)?;
    let manifest_hash = cas
        .put_bytes(
            ".chronoweave/checkpoint-manifest.json",
            manifest_json.as_bytes(),
        )?
        .ok_or_else(|| io::Error::other("failed storing checkpoint manifest in CAS"))?;

    let trimmed_label = label.trim();
    let effective_label = if trimmed_label.is_empty() {
        "manual"
    } else {
        trimmed_label
    };

    let id = with_immediate_tx(conn, |tx| {
        tx.execute(
            "INSERT INTO checkpoints (workspace_id, label, manifest_hash, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![workspace_id, effective_label, &manifest_hash, now_ms],
        )?;
        Ok::<_, rusqlite::Error>(tx.last_insert_rowid())
    })
    .map_err(|e| io::Error::other(e.to_string()))?;

    Ok(CreateCheckpointReport {
        id,
        label: effective_label.to_string(),
        manifest_hash,
        file_count,
        skipped_files,
        cap_exceeded,
        created_at: now_ms,
    })
}

/// Deletes a checkpoint row (`id` or `label`) from `checkpoints`. Its referenced CAS blobs become
/// eligible for future GC sweeps if no longer referenced elsewhere.
pub fn delete_checkpoint(
    conn: &mut Connection,
    workspace_id: i64,
    target: &str,
) -> io::Result<CheckpointSummary> {
    let cp = resolve_checkpoint_target(conn, workspace_id, Some(target))?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("checkpoint `{target}` not found")))?;

    with_immediate_tx(conn, |tx| {
        tx.execute(
            "DELETE FROM checkpoints WHERE workspace_id = ?1 AND id = ?2",
            params![workspace_id, cp.id],
        )?;
        Ok::<_, rusqlite::Error>(())
    })
    .map_err(|e| io::Error::other(e.to_string()))?;

    Ok(cp)
}

/// Lists checkpoints for `workspace_id`, newest first.
pub fn list_checkpoints(
    conn: &Connection,
    workspace_id: i64,
    limit: usize,
) -> rusqlite::Result<Vec<CheckpointSummary>> {
    let safe_limit = limit.clamp(1, 200) as i64;
    let mut stmt = conn.prepare(
        "SELECT id, label, manifest_hash, created_at
         FROM checkpoints
         WHERE workspace_id = ?1
         ORDER BY id DESC
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![workspace_id, safe_limit], |row| {
        Ok(CheckpointSummary {
            id: row.get(0)?,
            label: row.get(1)?,
            manifest_hash: row.get(2)?,
            created_at: row.get(3)?,
        })
    })?;
    rows.collect()
}

#[derive(Debug, Clone, Default)]
pub struct ProtectedCheckpoints {
    pub hashes: HashSet<String>,
    pub corrupt_ids: Vec<i64>,
}

/// Collects all CAS hashes protected by readable live checkpoints and records any missing/corrupt
/// checkpoint IDs without aborting, so GC can clean expired corrupt checkpoints safely and protect
/// valid blobs.
pub fn inspect_checkpoint_protected_hashes(
    conn: &Connection,
    cas: &CasStore,
) -> io::Result<ProtectedCheckpoints> {
    let mut cache = HashMap::new();
    inspect_checkpoint_protected_hashes_cached(conn, cas, &mut cache)
}

/// Same as `inspect_checkpoint_protected_hashes`, reusing parsed blob lists keyed by immutable
/// `manifest_hash` across GC transactions so large manifests are parsed at most once per GC run.
pub fn inspect_checkpoint_protected_hashes_cached(
    conn: &Connection,
    cas: &CasStore,
    manifest_cache: &mut HashMap<String, Option<Vec<String>>>,
) -> io::Result<ProtectedCheckpoints> {
    let mut out = ProtectedCheckpoints::default();
    let mut stmt = conn
        .prepare("SELECT id, manifest_hash FROM checkpoints")
        .map_err(|e| io::Error::other(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| io::Error::other(e.to_string()))?;

    for row_res in rows {
        let (cp_id, mhash) = row_res.map_err(|e| io::Error::other(e.to_string()))?;
        out.hashes.insert(mhash.clone());
        let cached = if let Some(entry) = manifest_cache.get(&mhash) {
            entry.clone()
        } else {
            let parsed = match cas.get_bytes(&mhash)? {
                Some(bytes) => match serde_json::from_slice::<CheckpointManifest>(&bytes) {
                    Ok(manifest) => Some(
                        manifest
                            .entries
                            .into_iter()
                            .filter_map(|e| e.blob_hash)
                            .collect::<Vec<_>>(),
                    ),
                    Err(_) => None,
                },
                None => None,
            };
            manifest_cache.insert(mhash.clone(), parsed.clone());
            parsed
        };
        match cached {
            Some(blob_hashes) => {
                for bh in blob_hashes {
                    out.hashes.insert(bh);
                }
            }
            None => {
                out.corrupt_ids.push(cp_id);
            }
        }
    }
    Ok(out)
}

/// Returns all CAS hashes referenced by live checkpoints (fail-closed: aborts with `Err`
/// if any checkpoint manifest cannot be read or parsed).
pub fn collect_checkpoint_protected_hashes(
    conn: &Connection,
    cas: &CasStore,
) -> io::Result<HashSet<String>> {
    let state = inspect_checkpoint_protected_hashes(conn, cas)?;
    if let Some(first_id) = state.corrupt_ids.first() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt or missing manifest for checkpoint #{first_id}"),
        ));
    }
    Ok(state.hashes)
}

/// Restores working-tree files from a recorded checkpoint (`id`, `label`, or latest if `None`).
pub fn rollback_checkpoint(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    target: Option<&str>,
    opts: &RollbackOptions,
    now_ms: i64,
) -> io::Result<RollbackReport> {
    let cp = resolve_checkpoint_target(conn, workspace_id, target)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                match target {
                    Some(t) => format!("checkpoint `{t}` not found"),
                    None => "no checkpoints found for this workspace".to_string(),
                },
            )
        })?;

    let manifest_bytes = cas.get_bytes(&cp.manifest_hash)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("checkpoint #{} manifest blob `{}` missing from CAS", cp.id, cp.manifest_hash),
        )
    })?;
    let manifest: CheckpointManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("corrupt manifest: {e}")))?;

    enum PlannedOp {
        Write(String, Vec<u8>),
        Delete(String),
        ResetToHead(String, Vec<u8>),
    }

    impl PlannedOp {
        fn rel_path(&self) -> &str {
            match self {
                Self::Write(p, _) | Self::Delete(p) | Self::ResetToHead(p, _) => p,
            }
        }
    }

    let mut ops = Vec::new();
    let mut restored_files = Vec::new();
    let mut deleted_files = Vec::new();
    let mut reset_to_head_files = Vec::new();
    let mut untouched_untracked_files = Vec::new();
    let mut untouched_skipped_files = Vec::new();
    let mut manifest_paths = HashSet::new();

    for entry in &manifest.entries {
        let norm = resolve_safe_workspace_rel_path(workspace_root, &entry.rel_path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsafe path in checkpoint manifest: {}", entry.rel_path),
            )
        })?;
        if is_sensitive_path(&norm) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing to restore sensitive path: {norm}"),
            ));
        }
        manifest_paths.insert(normalize_rel_path(&norm));

        if entry.kind == "skipped" {
            untouched_skipped_files.push(norm);
            continue;
        }

        match &entry.blob_hash {
            Some(hash) => {
                let bytes = cas.get_bytes(hash)?.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("CAS blob `{hash}` missing for checkpoint path `{norm}`"),
                    )
                })?;
                restored_files.push(norm.clone());
                ops.push(PlannedOp::Write(norm, bytes));
            }
            None => {
                deleted_files.push(norm.clone());
                ops.push(PlannedOp::Delete(norm));
            }
        }
    }

    let current_dirty = git_dirty_files(workspace_root).unwrap_or_default();
    let cwignore = read_cwignore(workspace_root);
    let gitignore = read_gitignore_rules(workspace_root);

    for item in current_dirty {
        let Some(norm) = resolve_safe_workspace_rel_path(workspace_root, &item.rel_path) else {
            continue;
        };
        if is_sensitive_path(&norm)
            || is_ignored_dir_path(&norm)
            || is_cwignored(&norm, &cwignore)
            || is_gitignored(&norm, &gitignore)
        {
            continue;
        }
        if manifest_paths.contains(&normalize_rel_path(&norm)) {
            continue;
        }

        let disk_path = workspace_root.join(&norm);
        if disk_path.is_dir() {
            continue;
        }

        // Preserve any post-checkpoint binary/non-UTF8/oversized dirty file unless `--force`.
        if !opts.force && disk_path.exists() {
            if let Ok(cur_bytes) = read_file_with_retry(&disk_path) {
                if cur_bytes.len() > cas.max_file_bytes() || is_binary_or_non_utf8(&cur_bytes) {
                    untouched_skipped_files.push(norm);
                    continue;
                }
            }
        }

        if item.kind == DirtyKind::Untracked {
            if opts.force {
                deleted_files.push(norm.clone());
                ops.push(PlannedOp::Delete(norm));
            } else {
                untouched_untracked_files.push(norm);
            }
            continue;
        }

        match read_head_baseline_filtered(workspace_root, &norm)? {
            Some(head_bytes) => {
                reset_to_head_files.push(norm.clone());
                ops.push(PlannedOp::ResetToHead(norm, head_bytes));
            }
            None => {
                if opts.force || item.kind == DirtyKind::Added {
                    deleted_files.push(norm.clone());
                    ops.push(PlannedOp::Delete(norm));
                } else {
                    untouched_untracked_files.push(norm);
                }
            }
        }
    }

    if opts.dry_run {
        return Ok(RollbackReport {
            checkpoint_id: cp.id,
            label: cp.label,
            safety_checkpoint_id: None,
            restored_files,
            deleted_files,
            reset_to_head_files,
            untouched_untracked_files,
            untouched_skipped_files,
            dry_run: true,
        });
    }

    let safety_checkpoint_id = if opts.create_safety_checkpoint {
        let safety_label = format!("pre-rollback-{}", cp.id);
        let safety = create_checkpoint(
            conn,
            cas,
            workspace_id,
            workspace_root,
            &safety_label,
            now_ms,
        )?;
        if !opts.force && safety.skipped_files > 0 {
            if let Ok(Some(s_bytes)) = cas.get_bytes(&safety.manifest_hash) {
                if let Ok(s_manifest) = serde_json::from_slice::<CheckpointManifest>(&s_bytes) {
                    let skipped_in_safety: HashSet<String> = s_manifest
                        .entries
                        .into_iter()
                        .filter(|e| e.kind == "skipped")
                        .map(|e| normalize_rel_path(&e.rel_path))
                        .collect();
                    let blocked: Vec<String> = ops
                        .iter()
                        .map(|op| op.rel_path().to_string())
                        .filter(|p| skipped_in_safety.contains(&normalize_rel_path(p)))
                        .collect();
                    if !blocked.is_empty() {
                        return Err(io::Error::other(format!(
                            "refusing rollback: safety backup skipped binary/oversized file(s) {}; pass --force to override",
                            blocked.join(", ")
                        )));
                    }
                }
            }
        }
        Some(safety.id)
    } else {
        None
    };

    let mut touched_paths = Vec::new();
    for op in ops {
        match op {
            PlannedOp::Write(rel, bytes) | PlannedOp::ResetToHead(rel, bytes) => {
                let target_path = workspace_root.join(&rel);
                write_file_atomic_with_retry(&target_path, &bytes)?;
                touched_paths.push(rel);
            }
            PlannedOp::Delete(rel) => {
                let target_path = workspace_root.join(&rel);
                match retry_sharing_violation(|| fs::remove_file(&target_path)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                touched_paths.push(rel);
            }
        }
    }

    for (idx, rel) in touched_paths.iter().enumerate() {
        let rev_ts = now_ms + 1 + idx as i64;
        if let Err(e) = capture_file_revision_with_kind(
            conn,
            cas,
            workspace_id,
            workspace_root,
            None,
            "rollback",
            None,
            rel,
            None,
            Some("rollback"),
            rev_ts,
        ) {
            eprintln!("cw rollback: warning: failed recording revision for `{rel}`: {e}");
        }
    }

    Ok(RollbackReport {
        checkpoint_id: cp.id,
        label: cp.label,
        safety_checkpoint_id,
        restored_files,
        deleted_files,
        reset_to_head_files,
        untouched_untracked_files,
        untouched_skipped_files,
        dry_run: false,
    })
}

fn resolve_checkpoint_target(
    conn: &Connection,
    workspace_id: i64,
    target: Option<&str>,
) -> io::Result<Option<CheckpointSummary>> {
    let map_row = |row: &rusqlite::Row<'_>| {
        Ok(CheckpointSummary {
            id: row.get(0)?,
            label: row.get(1)?,
            manifest_hash: row.get(2)?,
            created_at: row.get(3)?,
        })
    };

    let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) else {
        return conn
            .query_row(
                "SELECT id, label, manifest_hash, created_at
                 FROM checkpoints WHERE workspace_id = ?1
                 ORDER BY id DESC LIMIT 1",
                params![workspace_id],
                map_row,
            )
            .optional()
            .map_err(|e| io::Error::other(e.to_string()));
    };

    if let Some(id_str) = raw.strip_prefix('#') {
        if let Ok(id) = id_str.parse::<i64>() {
            return conn
                .query_row(
                    "SELECT id, label, manifest_hash, created_at
                     FROM checkpoints WHERE workspace_id = ?1 AND id = ?2",
                    params![workspace_id, id],
                    map_row,
                )
                .optional()
                .map_err(|e| io::Error::other(e.to_string()));
        }
    }

    if let Ok(id) = raw.parse::<i64>() {
        let by_id = conn
            .query_row(
                "SELECT id, label, manifest_hash, created_at
                 FROM checkpoints WHERE workspace_id = ?1 AND id = ?2",
                params![workspace_id, id],
                map_row,
            )
            .optional()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let by_label = conn
            .query_row(
                "SELECT id, label, manifest_hash, created_at
                 FROM checkpoints WHERE workspace_id = ?1 AND label = ?2
                 ORDER BY id DESC LIMIT 1",
                params![workspace_id, raw],
                map_row,
            )
            .optional()
            .map_err(|e| io::Error::other(e.to_string()))?;

        return match (by_id, by_label) {
            (Some(id_cp), Some(lbl_cp)) if id_cp.id != lbl_cp.id => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "ambiguous checkpoint target `{raw}`: matches id #{} (label=`{}`) and checkpoint #{} (label=`{raw}`); pass `#{}` to select by id",
                    id_cp.id, id_cp.label, lbl_cp.id, id_cp.id
                ),
            )),
            (Some(id_cp), _) => Ok(Some(id_cp)),
            (None, Some(lbl_cp)) => Ok(Some(lbl_cp)),
            (None, None) => Ok(None),
        };
    }

    conn.query_row(
        "SELECT id, label, manifest_hash, created_at
         FROM checkpoints WHERE workspace_id = ?1 AND label = ?2
         ORDER BY id DESC LIMIT 1",
        params![workspace_id, raw],
        map_row,
    )
    .optional()
    .map_err(|e| io::Error::other(e.to_string()))
}

fn write_file_atomic_with_retry(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid target path"))?;
    fs::create_dir_all(parent)?;

    let seq = CP_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".cw-rb-{}-{seq}.tmp", std::process::id()));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    if let Err(err) = retry_sharing_violation(|| fs::rename(&tmp_path, target)) {
        let _ = retry_sharing_violation(|| fs::remove_file(&tmp_path));
        return Err(err);
    }
    Ok(())
}
