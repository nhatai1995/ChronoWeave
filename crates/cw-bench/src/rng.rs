//! Seeded randomness and a simulated wall clock, so every run with the same seed is identical.

/// SplitMix64: tiny, fast, good enough for workload shaping (not for cryptography).
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform integer in `[lo, hi]` (inclusive). Returns `lo` when the range is empty.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + self.next_u64() % (hi - lo + 1)
    }

    /// True with probability `percent / 100`.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.next_u64() % 100 < percent
    }
}

const SECOND_MS: i64 = 1_000;
const HOUR_MS: i64 = 3_600_000;
/// 2026-01-01T00:00:00Z: a fixed origin keeps timestamps identical across runs.
const EPOCH_ORIGIN_MS: i64 = 1_767_225_600_000;

/// Simulated agent rhythm: edits 5–120 s apart, sessions of 1–3 h, 1–16 h breaks between sessions.
#[derive(Debug, Clone)]
pub struct SimClock {
    now_ms: i64,
    session_end_ms: i64,
    session_index: u64,
}

impl SimClock {
    pub fn new(rng: &mut SplitMix64) -> Self {
        let session_len = rng.range(1, 3) as i64 * HOUR_MS;
        Self {
            now_ms: EPOCH_ORIGIN_MS,
            session_end_ms: EPOCH_ORIGIN_MS + session_len,
            session_index: 0,
        }
    }

    pub fn now_ms(&self) -> i64 {
        self.now_ms
    }

    pub fn session_index(&self) -> u64 {
        self.session_index
    }

    /// Moves time forward without opening a session (e.g. while a command runs).
    pub fn advance(&mut self, ms: i64) {
        self.now_ms += ms.max(0);
    }

    /// Advances to the next event; returns true when this step started a new session.
    pub fn tick(&mut self, rng: &mut SplitMix64) -> bool {
        self.now_ms += rng.range(5, 120) as i64 * SECOND_MS;
        if self.now_ms < self.session_end_ms {
            return false;
        }
        self.break_session(rng);
        true
    }

    /// Ends the current session now: a 1–16 h break, then a new 1–3 h session.
    pub fn break_session(&mut self, rng: &mut SplitMix64) {
        self.now_ms += rng.range(1, 16) as i64 * HOUR_MS;
        self.session_end_ms = self.now_ms + rng.range(1, 3) as i64 * HOUR_MS;
        self.session_index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_yields_same_sequence() {
        let mut a = SplitMix64::new(42);
        let mut b = SplitMix64::new(42);
        let left: Vec<u64> = (0..16).map(|_| a.next_u64()).collect();
        let right: Vec<u64> = (0..16).map(|_| b.next_u64()).collect();
        assert_eq!(left, right);
    }

    #[test]
    fn range_stays_inside_bounds() {
        let mut rng = SplitMix64::new(7);
        assert!((0..1_000).map(|_| rng.range(5, 120)).all(|v| (5..=120).contains(&v)));
    }

    #[test]
    fn clock_is_monotonic_and_opens_new_sessions() {
        let mut rng = SplitMix64::new(1);
        let mut clock = SimClock::new(&mut rng);
        let mut last = clock.now_ms();
        for _ in 0..2_000 {
            clock.tick(&mut rng);
            assert!(clock.now_ms() > last);
            last = clock.now_ms();
        }
        assert!(clock.session_index() > 0);
    }
}
