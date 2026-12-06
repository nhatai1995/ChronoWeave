use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(2);

/// Coalesces rapid file-change notifications per path until `delay` elapses without updates
/// OR `max_wait` elapses since the first pending update, while supporting explicit `.flush()`.
#[derive(Debug)]
pub struct PathDebouncer {
    delay: Duration,
    max_wait: Duration,
    // (first_seen, last_seen)
    pending: HashMap<PathBuf, (Instant, Instant)>,
}

impl PathDebouncer {
    pub fn new(delay: Duration) -> Self {
        Self::with_max_wait(delay, DEFAULT_MAX_WAIT)
    }

    pub fn with_max_wait(delay: Duration, max_wait: Duration) -> Self {
        Self {
            delay,
            max_wait,
            pending: HashMap::new(),
        }
    }

    /// Records or refreshes the timestamp for `path` (keeping `first_seen` fixed).
    pub fn push(&mut self, path: impl Into<PathBuf>, now: Instant) {
        self.pending
            .entry(path.into())
            .and_modify(|(_, last)| *last = now)
            .or_insert((now, now));
    }

    /// Removes a specific path if already queued.
    pub fn remove(&mut self, path: &Path) {
        self.pending.remove(path);
    }

    /// Drains all paths whose quiet `delay` or bounded `max_wait` has elapsed by `now`.
    pub fn drain_ready(&mut self, now: Instant) -> Vec<PathBuf> {
        let delay = self.delay;
        let max_wait = self.max_wait;
        let mut ready = Vec::new();
        self.pending.retain(|path, (first, last)| {
            let quiet_elapsed = now.saturating_duration_since(*last) >= delay;
            let max_elapsed = now.saturating_duration_since(*first) >= max_wait;
            if quiet_elapsed || max_elapsed {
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
