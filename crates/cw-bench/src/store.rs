//! The throw-away ChronoWeave store under test plus everything measured about it.
//!
//! Kept apart from any one workspace replay so later slices (episodes, restore, more corpora)
//! can keep ingesting into the same store after a replay ends.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use cw_core::cas::CasStore;
use cw_core::config::CwConfig;
use rusqlite::Connection;

use crate::measure::{self, LatencyRecorder, StorageSnapshot};
use crate::safety::ScratchPath;
use crate::BenchResult;

pub struct Store {
    pub conn: Connection,
    pub cas: CasStore,
    pub latency: LatencyRecorder,
    pub snapshots: Vec<StorageSnapshot>,
    stream: blake3::Hasher,
    seen_content: HashSet<[u8; 32]>,
    logical_unique_bytes: u64,
    max_file_bytes: usize,
}

impl Store {
    /// Creates `graph.db` and the CAS inside `data` with fixed default config (AC-SAFE-04).
    pub fn open(data: &ScratchPath) -> BenchResult<Self> {
        let mut conn = cw_core::db::open_db(&data.as_path().join("graph.db"))?;
        cw_core::db::init_db(&mut conn)?;
        let max_file_bytes = CwConfig::default().max_file_bytes;
        let cas = CasStore::new(data.as_path().join("objects"), max_file_bytes);
        Ok(Self {
            conn,
            cas,
            latency: LatencyRecorder::default(),
            snapshots: Vec::new(),
            stream: blake3::Hasher::new(),
            seen_content: HashSet::new(),
            logical_unique_bytes: 0,
            max_file_bytes,
        })
    }

    /// Feeds one canonical event line into the determinism hash.
    pub fn record_stream(&mut self, line: &str) {
        self.stream.update(line.as_bytes());
    }

    pub fn stream_hash(&self) -> String {
        self.stream.clone().finalize().to_hex().to_string()
    }

    /// Hashes the file as written (`-` if absent) and tracks unique logical bytes for CAS ratios.
    pub fn track_content(&mut self, path: &Path) -> String {
        let Ok(bytes) = fs::read(path) else {
            return "-".to_string();
        };
        let hash = blake3::hash(&bytes);
        if bytes.len() <= self.max_file_bytes && self.seen_content.insert(*hash.as_bytes()) {
            self.logical_unique_bytes += bytes.len() as u64;
        }
        hash.to_hex().to_string()
    }

    pub fn snapshot(&mut self, events: u64) -> BenchResult<()> {
        let counts = measure::DriverCounts { events, logical_unique_bytes: self.logical_unique_bytes };
        let snap = measure::snapshot(&self.conn, &self.cas, counts)?;
        self.snapshots.push(snap);
        Ok(())
    }

    pub fn last_snapshot_events(&self) -> Option<u64> {
        self.snapshots.last().map(|s| s.events)
    }

    pub fn row_counts(&self) -> BenchResult<BTreeMap<String, u64>> {
        measure::db_row_counts(&self.conn)
    }

    /// The workspace root the DB itself recorded (checked before checkpoints, AC-SAFE-09).
    pub fn workspace_root(&self, workspace_id: i64) -> BenchResult<String> {
        let root = self.conn.query_row("SELECT root_path FROM workspaces WHERE id = ?1", [workspace_id], |r| r.get(0))?;
        Ok(root)
    }
}
