//! Seeded synthetic test-command runs that interleave with real edits (`cmd_noise` events).

use crate::rng::SplitMix64;

const FAIL_PERCENT: u64 = 5;
const MIN_OUTPUT_BYTES: u64 = 512;
const MAX_OUTPUT_BYTES: u64 = 16 * 1024;

/// One simulated command and its captured output (noise and planted episodes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimCommand {
    pub command: String,
    pub exit_code: i32,
    pub duration_ms: i64,
    pub output: String,
}

/// The test runner family a corpus uses, which shapes command text and output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runner {
    Cargo,
    Npm,
}

/// Builds a test command scoped to the top-level dir of `touched` (a recently written path).
pub fn make_command(rng: &mut SplitMix64, runner: Runner, touched: &str) -> SimCommand {
    let scope = touched.split('/').next().unwrap_or("root");
    let failed = rng.chance(FAIL_PERCENT);
    let command = match runner {
        Runner::Cargo => format!("cargo test -p {scope}"),
        Runner::Npm => format!("npm test -- {scope}"),
    };
    let target_len = rng.range(MIN_OUTPUT_BYTES, MAX_OUTPUT_BYTES) as usize;
    let output = render_output(rng, runner, touched, failed, target_len);
    SimCommand {
        command,
        exit_code: i32::from(failed),
        duration_ms: rng.range(300, 60_000) as i64,
        output,
    }
}

fn render_output(rng: &mut SplitMix64, runner: Runner, touched: &str, failed: bool, target_len: usize) -> String {
    let mut out = String::with_capacity(target_len + 256);
    let mut case = 0u64;
    while out.len() < target_len {
        case += 1;
        let id = rng.next_u64() % 10_000;
        match runner {
            Runner::Cargo => out.push_str(&format!("test tests::case_{case}_{id} ... ok\n")),
            Runner::Npm => out.push_str(&format!("  \u{2713} case {case} ({id} ms)\n")),
        }
    }
    if failed {
        let line = rng.range(1, 400);
        match runner {
            Runner::Cargo => out.push_str(&format!(
                "error[E0308]: mismatched types\n --> {touched}:{line}:9\ntest result: FAILED. 1 failed\n"
            )),
            Runner::Npm => out.push_str(&format!(
                "FAIL {touched}\n  AssertionError: expected true to be false\n    at {touched}:{line}:5\n"
            )),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_command() {
        let a = make_command(&mut SplitMix64::new(9), Runner::Cargo, "crates/x.rs");
        let b = make_command(&mut SplitMix64::new(9), Runner::Cargo, "crates/x.rs");
        assert_eq!(a, b);
    }

    #[test]
    fn failing_output_mentions_the_touched_file() {
        let mut rng = SplitMix64::new(3);
        let failing = (0..500)
            .map(|_| make_command(&mut rng, Runner::Npm, "src/app.ts"))
            .find(|c| c.exit_code != 0)
            .expect("some command fails at 5%");
        assert!(failing.output.contains("src/app.ts"));
    }
}
