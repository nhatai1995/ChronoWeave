use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Coalesces rapid file-change notifications per path until `delay` elapses,
/// while supporting explicit `.flush()` before command boundaries or shutdown.
#[derive(Debug)]
pub struct PathDebouncer {
    delay: Duration,
    pending: HashMap<PathBuf, Instant>,
}

impl PathDebouncer {
    pub fn new(delay: Duration) -> Self {
        Self {
            delay,
            pending: HashMap::new(),
        }
    }

    /// Records or refreshes the timestamp for `path`.
    pub fn push(&mut self, path: impl Into<PathBuf>, now: Instant) {
        self.pending.insert(path.into(), now);
    }

    /// Removes a specific path if already queued.
    pub fn remove(&mut self, path: &Path) {
        self.pending.remove(path);
    }

    /// Drains all paths whose last event is at least `delay` old at `now`.
    pub fn drain_ready(&mut self, now: Instant) -> Vec<PathBuf> {
        let delay = self.delay;
        let mut ready = Vec::new();
        self.pending.retain(|path, ts| {
            if now.saturating_duration_since(*ts) >= delay {
                ready.push(path.clone());
                false
            } else {
                true
            }
        });
        ready.sort();
        ready
    }

    /// Immediately drains all pending paths regardless of elapsed debounce delay.
    pub fn flush(&mut self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self.pending.drain().map(|(p, _)| p).collect();
        out.sort();
        out
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }
}
