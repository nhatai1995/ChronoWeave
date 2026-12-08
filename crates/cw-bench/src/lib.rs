//! Deterministic, LLM-free engine benchmark for ChronoWeave.
//!
//! Replays real git history into a throw-away data dir through `cw-core` APIs and measures
//! storage growth and ingest latency. See `docs/changes/engine-bench/plan.md`.

pub mod corpus;
pub mod episode;
pub mod gitcmd;
pub mod measure;
pub mod noise;
pub mod probe;
pub mod quality;
pub mod replay;
pub mod report;
pub mod rng;
pub mod safety;
pub mod store;

use std::fmt;
use std::io;

/// Every failure the benchmark can hit; `Unsafe` means a safety guard refused to proceed.
#[derive(Debug)]
pub enum BenchError {
    Unsafe(String),
    Git(String),
    Io(io::Error),
    /// A measurement broke an invariant it relies on (e.g. a read probe changed the DB).
    Invariant(String),
    Db(rusqlite::Error),
    Usage(String),
}

impl fmt::Display for BenchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsafe(msg) => write!(f, "refused (safety): {msg}"),
            Self::Git(msg) => write!(f, "git: {msg}"),
            Self::Io(e) => write!(f, "io: {e}"),
            Self::Invariant(msg) => write!(f, "invariant broken: {msg}"),
            Self::Db(e) => write!(f, "sqlite: {e}"),
            Self::Usage(msg) => write!(f, "usage: {msg}"),
        }
    }
}

impl std::error::Error for BenchError {}

impl From<io::Error> for BenchError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<rusqlite::Error> for BenchError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e)
    }
}

pub type BenchResult<T> = Result<T, BenchError>;

/// Benchmark size presets (target number of ingested events).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Smoke,
    Quick,
    Full,
}

impl Tier {
    pub fn target_events(self) -> u64 {
        match self {
            Self::Smoke => 10_000,
            Self::Quick => 100_000,
            Self::Full => 1_000_000,
        }
    }

    pub fn parse(raw: &str) -> BenchResult<Self> {
        match raw {
            "smoke" => Ok(Self::Smoke),
            "quick" => Ok(Self::Quick),
            "full" => Ok(Self::Full),
            other => Err(BenchError::Usage(format!("unknown tier `{other}` (smoke|quick|full)"))),
        }
    }
}
