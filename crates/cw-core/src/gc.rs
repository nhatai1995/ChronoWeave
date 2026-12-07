use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use rusqlite::{params, Connection, Transaction};

use crate::cas::CasStore;
use crate::checkpoint::inspect_checkpoint_protected_hashes_cached;
use crate::config::CwConfig;
use crate::db::{
    checkpoint_truncate_with_retry, cleanup_orphaned_embeddings, cleanup_orphaned_links,
    collect_unreferenced_hashes, delete_fts_entities, purge_cas_inside_tx, with_immediate_tx,
    ForgetError,
};

const MS_PER_DAY: i64 = 86_400_000;
const QUOTA_BATCH_LIMIT: i64 = 20;
const DEFAULT_ORPHAN_GRACE_SECS: u64 = 60;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    pub expired_revisions: usize,
    pub expired_commands: usize,
    pub quota_evicted_revisions: usize,
    pub deleted_blobs: usize,
    pub bytes_freed: u64,
    pub total_bytes_after: u64,
    pub wal_checkpoint_completed: bool,
    pub corrupt_checkpoints: usize,
}

/// Runs retention sweep, per-workspace & global CAS quota eviction, and orphan CAS cleanup.
pub fn run_gc(
    conn: &mut Connection,
    cas: &CasStore,
    cfg: &CwConfig,
    now_ms: i64,
) -> Result<GcReport, ForgetError> {
    run_gc_with_grace(conn, cas, cfg, now_ms, DEFAULT_ORPHAN_GRACE_SECS)
}

/// Runs full GC with an explicit minimum age (`orphan_grace_secs`) for deleting unreferenced CAS blobs.
/// Protects checkpoint blobs inside every deletion transaction (`N4`) and lets retention purge expired
/// corrupt checkpoints without locking GC permanently (`N3`).
pub fn run_gc_with_grace(
    conn: &mut Connection,
    cas: &CasStore,
    cfg: &CwConfig,
    now_ms: i64,
    orphan_grace_secs: u64,
) -> Result<GcReport, ForgetError> {
    let mut report = GcReport::default();
    let mut manifest_cache: HashMap<String, Option<Vec<String>>> = HashMap::new();

    let cutoff_ms = now_ms.saturating_sub(i64::from(cfg.retention_days).saturating_mul(MS_PER_DAY));
    let (expired_checkpoints, purged_embeddings) =
        run_retention_sweep(conn, cas, cutoff_ms, &mut manifest_cache, &mut report)?;

    if report.corrupt_checkpoints == 0 {
        let ws_quota_bytes = cfg.cas_workspace_quota_mb.saturating_mul(1024 * 1024);
        run_workspace_quota_sweep(conn, cas, ws_quota_bytes, &mut manifest_cache, &mut report)?;

        if report.corrupt_checkpoints == 0 {
            let global_quota_bytes = cfg.cas_global_quota_mb.saturating_mul(1024 * 1024);
            run_global_quota_sweep(
                conn,
                cas,
                global_quota_bytes,
                &mut manifest_cache,
                &mut report,
            )?;
        }

        if report.corrupt_checkpoints == 0 {
            sweep_orphan_blobs(conn, cas, orphan_grace_secs, &mut manifest_cache, &mut report)?;
        }
    }

    let modified_db = report.expired_revisions > 0
        || report.expired_commands > 0
        || report.quota_evicted_revisions > 0
        || expired_checkpoints > 0
        || purged_embeddings > 0;
    if modified_db {
        conn.execute_batch("INSERT INTO memory_fts(memory_fts) VALUES('optimize');")?;
        report.wal_checkpoint_completed = checkpoint_truncate_with_retry(conn)?;
    } else {
        report.wal_checkpoint_completed = true;
    }

    report.total_bytes_after = cas.total_size_bytes()?;
    Ok(report)
}

fn run_retention_sweep(
    conn: &mut Connection,
    cas: &CasStore,
    cutoff_ms: i64,
    manifest_cache: &mut HashMap<String, Option<Vec<String>>>,
    report: &mut GcReport,
) -> Result<(usize, usize), ForgetError> {
    let (exp_revs, exp_cmds, exp_cps, purged_embs, deleted_blobs, freed, corrupt_cps) =
        with_immediate_tx(conn, |tx| {
        let rev_rows = query_revs_by_sql(
            tx,
            "SELECT id, workspace_id, prev_blob_hash, new_blob_hash
             FROM file_revisions WHERE created_at < ?1",
            params![cutoff_ms],
        )?;
        let cmd_rows = query_ws_entity_pairs(
            tx,
            "SELECT workspace_id, id FROM command_runs WHERE created_at < ?1",
            params![cutoff_ms],
        )?;
        let handoff_rows = query_ws_entity_pairs(
            tx,
            "SELECT workspace_id, id FROM handoffs WHERE created_at < ?1",
            params![cutoff_ms],
        )?;

        let mut affected_ws = HashSet::new();
        let mut rev_by_ws: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut candidates = HashSet::new();
        for (id, ws_id, prev_h, new_h) in &rev_rows {
            affected_ws.insert(*ws_id);
            rev_by_ws.entry(*ws_id).or_default().push(*id);
            if let Some(h) = prev_h {
                candidates.insert(h.clone());
            }
            if let Some(h) = new_h {
                candidates.insert(h.clone());
            }
        }
        let mut cmd_by_ws: HashMap<i64, Vec<i64>> = HashMap::new();
        for (ws_id, id) in &cmd_rows {
            affected_ws.insert(*ws_id);
            cmd_by_ws.entry(*ws_id).or_default().push(*id);
        }
        let mut handoff_by_ws: HashMap<i64, Vec<i64>> = HashMap::new();
        for (ws_id, id) in &handoff_rows {
            affected_ws.insert(*ws_id);
            handoff_by_ws.entry(*ws_id).or_default().push(*id);
        }

        for (ws_id, ids) in &rev_by_ws {
            delete_fts_entities(tx, *ws_id, "file_rev", ids)?;
        }
        for (ws_id, ids) in &cmd_by_ws {
            delete_fts_entities(tx, *ws_id, "cmd", ids)?;
        }
        for (ws_id, ids) in &handoff_by_ws {
            delete_fts_entities(tx, *ws_id, "handoff", ids)?;
        }

        if !rev_rows.is_empty() {
            tx.execute(
                "UPDATE file_revisions SET reverted_by_rev_id = NULL
                 WHERE reverted_by_rev_id IN (SELECT id FROM file_revisions WHERE created_at < ?1)",
                params![cutoff_ms],
            )?;
            tx.execute(
                "DELETE FROM file_revisions WHERE created_at < ?1",
                params![cutoff_ms],
            )?;
        }
        if !cmd_rows.is_empty() {
            tx.execute(
                "DELETE FROM command_runs WHERE created_at < ?1",
                params![cutoff_ms],
            )?;
        }
        if !handoff_rows.is_empty() {
            tx.execute(
                "DELETE FROM handoffs WHERE created_at < ?1",
                params![cutoff_ms],
            )?;
        }
        let exp_cps = tx.execute(
            "DELETE FROM checkpoints WHERE created_at < ?1",
            params![cutoff_ms],
        )?;
        tx.execute(
            "UPDATE file_revisions SET session_id = NULL
             WHERE session_id IN (SELECT id FROM work_sessions WHERE last_active_at < ?1)",
            params![cutoff_ms],
        )?;
        tx.execute(
            "UPDATE command_runs SET session_id = NULL
             WHERE session_id IN (SELECT id FROM work_sessions WHERE last_active_at < ?1)",
            params![cutoff_ms],
        )?;
        tx.execute(
            "DELETE FROM work_sessions WHERE last_active_at < ?1",
            params![cutoff_ms],
        )?;

        for ws_id in affected_ws {
            cleanup_orphaned_links(tx, ws_id)?;
        }
        let purged_embs = cleanup_orphaned_embeddings(tx)?;

        let cp_state = inspect_checkpoint_protected_hashes_cached(tx, cas, manifest_cache)?;
        if !cp_state.corrupt_ids.is_empty() {
            // Keep expired DB/checkpoint cleanup, but fail-closed on physical CAS deletion
            // while any remaining live checkpoint has a missing/corrupt manifest.
            return Ok::<_, ForgetError>((
                rev_rows.len(),
                cmd_rows.len(),
                exp_cps,
                purged_embs,
                0,
                0,
                cp_state.corrupt_ids.len(),
            ));
        }

        let mut orphans = collect_unreferenced_hashes(tx, candidates)?;
        orphans.retain(|h| !cp_state.hashes.contains(h));
        let (deleted, freed) = purge_orphans_with_size(cas, &orphans)?;
        Ok::<_, ForgetError>((
            rev_rows.len(),
            cmd_rows.len(),
            exp_cps,
            purged_embs,
            deleted,
            freed,
            0,
        ))
    })?;

    report.expired_revisions += exp_revs;
    report.expired_commands += exp_cmds;
    report.deleted_blobs += deleted_blobs;
    report.bytes_freed = report.bytes_freed.saturating_add(freed);
    report.corrupt_checkpoints = report.corrupt_checkpoints.max(corrupt_cps);
    Ok((exp_cps, purged_embs))
}

fn run_workspace_quota_sweep(
    conn: &mut Connection,
    cas: &CasStore,
    ws_quota_bytes: u64,
    manifest_cache: &mut HashMap<String, Option<Vec<String>>>,
    report: &mut GcReport,
) -> Result<(), ForgetError> {
    let ws_ids: Vec<i64> = {
        let mut stmt =
            conn.prepare("SELECT DISTINCT workspace_id FROM file_revisions ORDER BY workspace_id ASC")?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    let cp_state = inspect_checkpoint_protected_hashes_cached(conn, cas, manifest_cache)?;
    if !cp_state.corrupt_ids.is_empty() {
        report.corrupt_checkpoints = report.corrupt_checkpoints.max(cp_state.corrupt_ids.len());
        return Ok(());
    }

    for ws_id in ws_ids {
        let mut ws_evictable =
            workspace_evictable_cas_bytes(conn, cas, Some(ws_id), &cp_state.hashes)?;
        loop {
            if ws_evictable == 0 || ws_evictable <= ws_quota_bytes {
                break;
            }
            let target_free = ws_evictable.saturating_sub(ws_quota_bytes);
            let (evicted, deleted, freed, corrupt) = evict_oldest_revisions_batch(
                conn,
                cas,
                Some(ws_id),
                QUOTA_BATCH_LIMIT,
                target_free,
                manifest_cache,
            )?;
            if corrupt > 0 {
                report.corrupt_checkpoints = report.corrupt_checkpoints.max(corrupt);
                return Ok(());
            }
            report.quota_evicted_revisions += evicted;
            report.deleted_blobs += deleted;
            report.bytes_freed = report.bytes_freed.saturating_add(freed);
            if evicted == 0 {
                break;
            }
            if freed > 0 {
                ws_evictable = ws_evictable.saturating_sub(freed);
            } else {
                let latest_cp = inspect_checkpoint_protected_hashes_cached(conn, cas, manifest_cache)?;
                if !latest_cp.corrupt_ids.is_empty() {
                    report.corrupt_checkpoints =
                        report.corrupt_checkpoints.max(latest_cp.corrupt_ids.len());
                    return Ok(());
                }
                ws_evictable =
                    workspace_evictable_cas_bytes(conn, cas, Some(ws_id), &latest_cp.hashes)?;
            }
        }
    }
    Ok(())
}

fn run_global_quota_sweep(
    conn: &mut Connection,
    cas: &CasStore,
    global_quota_bytes: u64,
    manifest_cache: &mut HashMap<String, Option<Vec<String>>>,
    report: &mut GcReport,
) -> Result<(), ForgetError> {
    loop {
        let total_now = cas.total_size_bytes()?;
        if total_now <= global_quota_bytes {
            break;
        }
        let cp_state = inspect_checkpoint_protected_hashes_cached(conn, cas, manifest_cache)?;
        if !cp_state.corrupt_ids.is_empty() {
            report.corrupt_checkpoints = report.corrupt_checkpoints.max(cp_state.corrupt_ids.len());
            break;
        }
        let evictable = workspace_evictable_cas_bytes(conn, cas, None, &cp_state.hashes)?;
        if evictable == 0 {
            break;
        }
        let target_free = total_now.saturating_sub(global_quota_bytes);
        let (evicted, deleted, freed, corrupt) = evict_oldest_revisions_batch(
            conn,
            cas,
            None,
            QUOTA_BATCH_LIMIT,
            target_free,
            manifest_cache,
        )?;
        if corrupt > 0 {
            report.corrupt_checkpoints = report.corrupt_checkpoints.max(corrupt);
            break;
        }
        report.quota_evicted_revisions += evicted;
        report.deleted_blobs += deleted;
        report.bytes_freed = report.bytes_freed.saturating_add(freed);
        if evicted == 0 {
            break;
        }
    }
    Ok(())
}

fn evict_oldest_revisions_batch(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: Option<i64>,
    limit: i64,
    target_free_bytes: u64,
    manifest_cache: &mut HashMap<String, Option<Vec<String>>>,
) -> Result<(usize, usize, u64, usize), ForgetError> {
    with_immediate_tx(conn, |tx| {
        // N4: Recompute protected hashes inside the same BEGIN IMMEDIATE tx so concurrent checkpoints
        // cannot lose protection mid-GC, reusing parsed manifests from `manifest_cache`.
        let cp_state = inspect_checkpoint_protected_hashes_cached(tx, cas, manifest_cache)?;
        if !cp_state.corrupt_ids.is_empty() {
            return Ok((0, 0, 0, cp_state.corrupt_ids.len()));
        }
        let protected = &cp_state.hashes;

        let batch = match workspace_id {
            Some(ws_id) => query_revs_by_sql(
                tx,
                "SELECT id, workspace_id, prev_blob_hash, new_blob_hash
                 FROM file_revisions WHERE workspace_id = ?1
                 ORDER BY created_at ASC, id ASC LIMIT ?2",
                params![ws_id, limit],
            )?,
            None => query_revs_by_sql(
                tx,
                "SELECT id, workspace_id, prev_blob_hash, new_blob_hash
                 FROM file_revisions
                 ORDER BY created_at ASC, id ASC LIMIT ?1",
                params![limit],
            )?,
        };
        if batch.is_empty() {
            return Ok((0, 0, 0, 0));
        }

        let mut selected = Vec::with_capacity(batch.len());
        let mut seen_hashes = HashSet::new();
        let mut estimated_freed = 0u64;
        for row in batch {
            let (_, _, ref prev_h, ref new_h) = row;
            for h in [prev_h.as_deref(), new_h.as_deref()].into_iter().flatten() {
                if !protected.contains(h) && seen_hashes.insert(h.to_string()) {
                    if let Ok(Some(sz)) = cas.blob_size_bytes(h) {
                        estimated_freed = estimated_freed.saturating_add(sz);
                    }
                }
            }
            selected.push(row);
            if estimated_freed >= target_free_bytes {
                break;
            }
        }

        let mut rev_by_ws: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut candidates = HashSet::new();
        for (id, ws_id, prev_h, new_h) in &selected {
            rev_by_ws.entry(*ws_id).or_default().push(*id);
            if let Some(h) = prev_h {
                candidates.insert(h.clone());
            }
            if let Some(h) = new_h {
                candidates.insert(h.clone());
            }
        }

        {
            let mut clear_stmt =
                tx.prepare("UPDATE file_revisions SET reverted_by_rev_id = NULL WHERE reverted_by_rev_id = ?1")?;
            let mut del_stmt = tx.prepare("DELETE FROM file_revisions WHERE id = ?1")?;
            for (id, _, _, _) in &selected {
                clear_stmt.execute(params![id])?;
                del_stmt.execute(params![id])?;
            }
        }

        for (ws_id, ids) in &rev_by_ws {
            delete_fts_entities(tx, *ws_id, "file_rev", ids)?;
            cleanup_orphaned_links(tx, *ws_id)?;
        }

        let mut orphans = collect_unreferenced_hashes(tx, candidates)?;
        orphans.retain(|h| !protected.contains(h));
        let (deleted, freed) = purge_orphans_with_size(cas, &orphans)?;
        Ok::<_, ForgetError>((selected.len(), deleted, freed, 0))
    })
}

fn sweep_orphan_blobs(
    conn: &mut Connection,
    cas: &CasStore,
    orphan_grace_secs: u64,
    manifest_cache: &mut HashMap<String, Option<Vec<String>>>,
    report: &mut GcReport,
) -> Result<(), ForgetError> {
    let (deleted, freed, corrupt) = with_immediate_tx(conn, |tx| {
        let cp_state = inspect_checkpoint_protected_hashes_cached(tx, cas, manifest_cache)?;
        if !cp_state.corrupt_ids.is_empty() {
            return Ok::<_, ForgetError>((0, 0, cp_state.corrupt_ids.len()));
        }
        let mut live = cp_state.hashes;
        {
            let mut stmt = tx.prepare(
                "SELECT prev_blob_hash FROM file_revisions WHERE prev_blob_hash IS NOT NULL
                 UNION
                 SELECT new_blob_hash FROM file_revisions WHERE new_blob_hash IS NOT NULL
                 UNION
                 SELECT manifest_hash FROM checkpoints",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for h in rows {
                live.insert(h?);
            }
        }

        let now = SystemTime::now();
        let mut orphans = Vec::new();
        let mut orphan_size_total = 0u64;
        for (hash, size, mtime) in cas.list_blobs_with_sizes()? {
            if live.contains(&hash) {
                continue;
            }
            let old_enough = if orphan_grace_secs == 0 {
                true
            } else {
                now.duration_since(mtime)
                    .map(|d| d.as_secs() >= orphan_grace_secs)
                    .unwrap_or(true)
            };
            if old_enough {
                orphans.push(hash);
                orphan_size_total = orphan_size_total.saturating_add(size);
            }
        }
        let deleted = purge_cas_inside_tx(Some(cas), &orphans)?;
        let freed = if deleted == orphans.len() {
            orphan_size_total
        } else {
            0
        };
        Ok::<_, ForgetError>((deleted, freed, 0))
    })?;

    report.deleted_blobs += deleted;
    report.bytes_freed = report.bytes_freed.saturating_add(freed);
    report.corrupt_checkpoints = report.corrupt_checkpoints.max(corrupt);
    Ok(())
}

fn workspace_evictable_cas_bytes(
    conn: &Connection,
    cas: &CasStore,
    workspace_id: Option<i64>,
    protected: &HashSet<String>,
) -> Result<u64, ForgetError> {
    let mut total = 0u64;
    if let Some(ws_id) = workspace_id {
        let mut stmt = conn.prepare(
            "SELECT prev_blob_hash FROM file_revisions WHERE workspace_id = ?1 AND prev_blob_hash IS NOT NULL
             UNION
             SELECT new_blob_hash FROM file_revisions WHERE workspace_id = ?1 AND new_blob_hash IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![ws_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            let hash = row?;
            if protected.contains(&hash) {
                continue;
            }
            if let Some(sz) = cas.blob_size_bytes(&hash)? {
                total = total.saturating_add(sz);
            }
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT prev_blob_hash FROM file_revisions WHERE prev_blob_hash IS NOT NULL
             UNION
             SELECT new_blob_hash FROM file_revisions WHERE new_blob_hash IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            let hash = row?;
            if protected.contains(&hash) {
                continue;
            }
            if let Some(sz) = cas.blob_size_bytes(&hash)? {
                total = total.saturating_add(sz);
            }
        }
    }
    Ok(total)
}

fn purge_orphans_with_size(
    cas: &CasStore,
    orphans: &[String],
) -> Result<(usize, u64), ForgetError> {
    let mut freed = 0u64;
    let mut sizes = Vec::with_capacity(orphans.len());
    for h in orphans {
        let sz = cas.blob_size_bytes(h)?.unwrap_or(0);
        sizes.push(sz);
    }
    let deleted = purge_cas_inside_tx(Some(cas), orphans)?;
    if deleted > 0 {
        for (h, sz) in orphans.iter().zip(sizes.iter()) {
            if cas.blob_size_bytes(h)?.is_none() {
                freed = freed.saturating_add(*sz);
            }
        }
    }
    Ok((deleted, freed))
}

type RevHashRow = (i64, i64, Option<String>, Option<String>);

fn query_revs_by_sql<P: rusqlite::Params>(
    tx: &Transaction<'_>,
    sql: &str,
    params: P,
) -> rusqlite::Result<Vec<RevHashRow>> {
    let mut stmt = tx.prepare(sql)?;
    let rows = stmt
        .query_map(params, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn query_ws_entity_pairs<P: rusqlite::Params>(
    tx: &Transaction<'_>,
    sql: &str,
    params: P,
) -> rusqlite::Result<Vec<(i64, i64)>> {
    let mut stmt = tx.prepare(sql)?;
    let rows = stmt
        .query_map(params, |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}
