//! Latency sampling and storage snapshots.

use std::collections::BTreeMap;
use std::time::Duration;

use cw_core::cas::CasStore;
use rusqlite::Connection;
use serde::Serialize;

use crate::BenchResult;

pub const DECILES: usize = 10;
const NTFS_CLUSTER_BYTES: u64 = 4096;
const TABLES: [&str; 8] = [
    "workspaces",
    "work_sessions",
    "file_revisions",
    "command_runs",
    "causal_links",
    "handoffs",
    "checkpoints",
    "memory_embeddings",
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Percentiles {
    pub count: usize,
    pub p50_us: u32,
    pub p95_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpLatency {
    pub overall: Percentiles,
    /// Index i covers events in the i-th tenth of the target; `null` when the run stopped earlier.
    pub by_decile: Vec<Option<Percentiles>>,
}

/// Collects per-operation durations bucketed by how far into the run they happened.
#[derive(Debug, Default)]
pub struct LatencyRecorder {
    samples: BTreeMap<String, Vec<(usize, u32)>>,
}

impl LatencyRecorder {
    pub fn record(&mut self, op: &str, decile: usize, elapsed: Duration) {
        let micros = u32::try_from(elapsed.as_micros()).unwrap_or(u32::MAX);
        self.samples.entry(op.to_string()).or_default().push((decile.min(DECILES - 1), micros));
    }

    pub fn summarize(&self) -> BTreeMap<String, OpLatency> {
        self.samples
            .iter()
            .map(|(op, samples)| {
                let mut all: Vec<u32> = samples.iter().map(|(_, us)| *us).collect();
                let by_decile = (0..DECILES)
                    .map(|d| {
                        let mut bucket: Vec<u32> =
                            samples.iter().filter(|(sd, _)| *sd == d).map(|(_, us)| *us).collect();
                        percentiles(&mut bucket)
                    })
                    .collect();
                let overall = percentiles(&mut all).unwrap_or(Percentiles { count: 0, p50_us: 0, p95_us: 0, p99_us: 0, max_us: 0 });
                (op.clone(), OpLatency { overall, by_decile })
            })
            .collect()
    }
}

/// Nearest-rank percentiles; `None` for an empty sample.
pub fn percentiles(values: &mut [u32]) -> Option<Percentiles> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let rank = |p: usize| values[((values.len() * p).div_ceil(100)).clamp(1, values.len()) - 1];
    Some(Percentiles {
        count: values.len(),
        p50_us: rank(50),
        p95_us: rank(95),
        p99_us: rank(99),
        max_us: values[values.len() - 1],
    })
}

/// Storage state after `events` ingested events.
#[derive(Debug, Clone, Serialize)]
pub struct StorageSnapshot {
    pub events: u64,
    pub db_bytes: u64,
    pub db_freelist_bytes: u64,
    /// Bytes per table/index from `dbstat`; empty when the SQLite build lacks it.
    pub dbstat_bytes: BTreeMap<String, u64>,
    pub fts_index_bytes: u64,
    pub fts_content_bytes: u64,
    pub output_excerpt_bytes: u64,
    pub command_text_bytes: u64,
    pub causal_links_by_relation: BTreeMap<String, u64>,
    pub cas_blobs: u64,
    pub cas_compressed_bytes: u64,
    pub cas_on_disk_estimate_bytes: u64,
    pub cas_logical_unique_bytes: u64,
}

fn scalar_u64(conn: &Connection, sql: &str) -> BenchResult<u64> {
    let value: Option<i64> = conn.query_row(sql, [], |r| r.get(0))?;
    Ok(u64::try_from(value.unwrap_or(0)).unwrap_or(0))
}

fn grouped_u64(conn: &Connection, sql: &str) -> BenchResult<BTreeMap<String, u64>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (key, value) = row?;
        map.insert(key, u64::try_from(value).unwrap_or(0));
    }
    Ok(map)
}

/// Counters the replay driver tracks itself (not derivable from the DB).
#[derive(Debug, Clone, Copy)]
pub struct DriverCounts {
    pub events: u64,
    pub logical_unique_bytes: u64,
}

/// `dbstat` is optional in SQLite builds: only "no such table" means unavailable; other errors propagate.
fn dbstat_bytes(conn: &Connection) -> BenchResult<BTreeMap<String, u64>> {
    match grouped_u64(conn, "SELECT name, SUM(pgsize) FROM dbstat GROUP BY name") {
        Err(crate::BenchError::Db(e)) if e.to_string().contains("no such table") => Ok(BTreeMap::new()),
        other => other,
    }
}

/// Flushes the WAL, then measures DB and CAS.
pub fn snapshot(conn: &Connection, cas: &CasStore, counts: DriverCounts) -> BenchResult<StorageSnapshot> {
    let DriverCounts { events, logical_unique_bytes } = counts;
    cw_core::db::checkpoint_truncate_with_retry(conn)?;
    let page_size = scalar_u64(conn, "PRAGMA page_size")?;
    let blobs = cas.list_blobs_with_sizes()?;
    Ok(StorageSnapshot {
        events,
        db_bytes: page_size * scalar_u64(conn, "PRAGMA page_count")?,
        db_freelist_bytes: page_size * scalar_u64(conn, "PRAGMA freelist_count")?,
        dbstat_bytes: dbstat_bytes(conn)?,
        fts_index_bytes: scalar_u64(conn, "SELECT SUM(LENGTH(block)) FROM memory_fts_data")?,
        fts_content_bytes: scalar_u64(conn, "SELECT SUM(LENGTH(content)) FROM memory_fts")?,
        output_excerpt_bytes: scalar_u64(conn, "SELECT SUM(LENGTH(output_excerpt)) FROM command_runs")?,
        command_text_bytes: scalar_u64(conn, "SELECT SUM(LENGTH(command_redacted)) FROM command_runs")?,
        causal_links_by_relation: grouped_u64(conn, "SELECT relation, COUNT(*) FROM causal_links GROUP BY relation")?,
        cas_blobs: blobs.len() as u64,
        cas_compressed_bytes: blobs.iter().map(|(_, size, _)| *size).sum(),
        cas_on_disk_estimate_bytes: blobs.iter().map(|(_, size, _)| size.div_ceil(NTFS_CLUSTER_BYTES) * NTFS_CLUSTER_BYTES).sum(),
        cas_logical_unique_bytes: logical_unique_bytes,
    })
}

/// Row count of every core table; used to prove two runs with the same seed are identical.
pub fn db_row_counts(conn: &Connection) -> BenchResult<BTreeMap<String, u64>> {
    let mut counts = BTreeMap::new();
    for table in TABLES {
        counts.insert(table.to_string(), scalar_u64(conn, &format!("SELECT COUNT(*) FROM {table}"))?);
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_percentiles() {
        let mut values: Vec<u32> = (1..=100).collect();
        let p = percentiles(&mut values).expect("non-empty");
        assert_eq!((p.p50_us, p.p95_us, p.p99_us, p.max_us), (50, 95, 99, 100));
    }

    #[test]
    fn empty_sample_has_no_percentiles() {
        assert!(percentiles(&mut []).is_none());
    }

    #[test]
    fn recorder_buckets_by_decile() {
        let mut rec = LatencyRecorder::default();
        rec.record("op", 0, Duration::from_micros(10));
        rec.record("op", 42, Duration::from_micros(30));
        let summary = rec.summarize();
        let op = &summary["op"];
        assert_eq!(op.overall.count, 2);
        assert_eq!(op.by_decile[0].as_ref().map(|p| p.p50_us), Some(10));
        assert_eq!(op.by_decile[9].as_ref().map(|p| p.p50_us), Some(30));
    }
}
