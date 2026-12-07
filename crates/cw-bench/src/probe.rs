//! Read-path probes run at every decile of DB growth: search, timeline, capsule and a write
//! inside a rolled-back transaction. Probes use no RNG and must leave the DB unchanged.

use std::time::Instant;

use cw_core::compiler::CompileOptions;
use cw_core::db::NewFileRevision;
use cw_core::query::{SearchKindFilter, SearchQuery, TimelineKindFilter, TimelineQuery};
use rusqlite::TransactionBehavior;

use crate::store::Store;
use crate::{BenchError, BenchResult};

/// Repetitions per probe and decile; enough for a stable p95 without slowing the run.
const REPS: usize = 10;
const SEARCH_LIMIT: usize = 20;
const TIMELINE_LIMIT: usize = 50;
const CAPSULE_NONCE: &str = "cw-bench";
/// A hash no real blob has: the probe revision never matches history.
const PROBE_BLOB_HASH: &str = "cw-bench-probe";

/// Where in the run the probes happen and what they look for.
#[derive(Debug, Clone)]
pub struct ProbeContext {
    pub workspace_id: i64,
    pub now_ms: i64,
    pub decile: usize,
    /// A recently written path: drives search keywords and the rolled-back revision.
    pub recent_path: String,
}

/// Search keywords derived from `recent_path`: file stem, top-level dir, and a word every test command has.
pub fn keywords(recent_path: &str) -> Vec<String> {
    let file = recent_path.rsplit('/').next().unwrap_or(recent_path);
    let stem = file.split('.').next().unwrap_or(file);
    let top = recent_path.split_once('/').map_or("", |(dir, _)| dir);
    let mut words: Vec<String> = [stem, top, "test"].iter().map(|w| (*w).to_string()).collect();
    words.retain(|w| !w.is_empty());
    words.dedup();
    words
}

pub fn run_probes(store: &mut Store, ctx: &ProbeContext) -> BenchResult<()> {
    let before = revision_count(store)?;
    probe_fts(store, ctx)?;
    probe_timeline(store, ctx)?;
    probe_capsule(store, ctx)?;
    probe_record_tx(store, ctx)?;
    let after = revision_count(store)?;
    if before != after {
        return Err(BenchError::Invariant(format!("probes changed file_revisions from {before} to {after}")));
    }
    Ok(())
}

fn revision_count(store: &Store) -> BenchResult<i64> {
    Ok(store.conn.query_row("SELECT COUNT(*) FROM file_revisions", [], |r| r.get(0))?)
}

fn probe_fts(store: &mut Store, ctx: &ProbeContext) -> BenchResult<()> {
    for keyword in keywords(&ctx.recent_path) {
        let query = SearchQuery { keyword: &keyword, limit: SEARCH_LIMIT, since_hours: None, now_ms: ctx.now_ms, kind: SearchKindFilter::All };
        for _ in 0..REPS {
            let started = Instant::now();
            cw_core::query::query_search_hits(&store.conn, ctx.workspace_id, &query)?;
            store.latency.record("probe_fts", ctx.decile, started.elapsed());
        }
    }
    Ok(())
}

fn probe_timeline(store: &mut Store, ctx: &ProbeContext) -> BenchResult<()> {
    let query = TimelineQuery { limit: TIMELINE_LIMIT, since_hours: None, now_ms: ctx.now_ms, kind: TimelineKindFilter::All, rel_path: None };
    for _ in 0..REPS {
        let started = Instant::now();
        cw_core::query::query_timeline(&store.conn, ctx.workspace_id, &query)?;
        store.latency.record("probe_timeline", ctx.decile, started.elapsed());
    }
    Ok(())
}

fn probe_capsule(store: &mut Store, ctx: &ProbeContext) -> BenchResult<()> {
    let opts = CompileOptions { now_ms: ctx.now_ms, nonce: Some(CAPSULE_NONCE.to_string()), ..CompileOptions::default() };
    for _ in 0..REPS {
        let started = Instant::now();
        cw_core::compiler::compile_capsule(&store.conn, &store.cas, ctx.workspace_id, &opts)?;
        store.latency.record("probe_capsule", ctx.decile, started.elapsed());
    }
    Ok(())
}

/// Write-path cost at this DB size (seq, insert, revert detection, FTS) without keeping the row.
fn probe_record_tx(store: &mut Store, ctx: &ProbeContext) -> BenchResult<()> {
    let rev = NewFileRevision {
        workspace_id: ctx.workspace_id, session_id: None, source: "cw-bench-probe", agent_session_id: None,
        rel_path: &ctx.recent_path, prev_blob_hash: None, new_blob_hash: Some(PROBE_BLOB_HASH),
        lines_added: 1, lines_removed: 0, event_kind: "edit", created_at: ctx.now_ms,
    };
    for _ in 0..REPS {
        let tx = store.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let started = Instant::now();
        cw_core::db::record_file_revision_in_tx(&tx, &rev)?;
        let elapsed = started.elapsed();
        tx.rollback()?;
        store.latency.record("probe_record_tx", ctx.decile, elapsed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_come_from_stem_and_top_dir() {
        assert_eq!(keywords("src/app/main.rs"), ["main", "src", "test"]);
        assert_eq!(keywords("README.md"), ["README", "test"]);
    }
}
