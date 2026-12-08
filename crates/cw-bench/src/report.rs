//! `results.json` + `summary.md`, written atomically. Contains no file paths from the corpus.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::replay::ReplayOutcome;
use crate::{BenchResult, Tier};

#[derive(Debug, Clone, Serialize)]
pub struct Machine {
    pub os: String,
    pub arch: String,
    pub git: String,
    pub chronoweave_version: String,
}

impl Machine {
    pub fn detect() -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            git: crate::gitcmd::version(),
            chronoweave_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BytesPerEvent {
    pub db: f64,
    pub cas_compressed: f64,
    pub cas_on_disk_estimate: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub schema: u32,
    pub tier: Tier,
    pub seed: u64,
    pub target_events: u64,
    pub wall_seconds: f64,
    /// Synthetic parts of the stream; real edits come verbatim from git history.
    pub synthetic_components: Vec<String>,
    pub machine: Machine,
    pub bytes_per_event: BytesPerEvent,
    /// Whole-store measurements at top level; per-corpus parts under `corpora`.
    #[serde(flatten)]
    pub replay: ReplayOutcome,
}

/// Run parameters recorded next to the measurements.
#[derive(Debug, Clone, Copy)]
pub struct RunMeta {
    pub tier: Tier,
    pub seed: u64,
    pub target_events: u64,
    pub wall_seconds: f64,
}

impl RunReport {
    pub fn new(meta: RunMeta, replay: ReplayOutcome) -> Self {
        let bytes_per_event = per_event(&replay);
        Self {
            schema: 5,
            tier: meta.tier,
            seed: meta.seed,
            target_events: meta.target_events,
            wall_seconds: meta.wall_seconds,
            synthetic_components: vec!["cmd_noise".into(), "planted_episodes".into(), "simulated_clock".into()],
            machine: Machine::detect(),
            bytes_per_event,
            replay,
        }
    }
}

fn per_event(replay: &ReplayOutcome) -> BytesPerEvent {
    let events = replay.events.max(1) as f64;
    let last = replay.storage.last();
    let ratio = |pick: fn(&crate::measure::StorageSnapshot) -> u64| last.map_or(0.0, |s| pick(s) as f64 / events);
    BytesPerEvent {
        db: ratio(|s| s.db_bytes),
        cas_compressed: ratio(|s| s.cas_compressed_bytes),
        cas_on_disk_estimate: ratio(|s| s.cas_on_disk_estimate_bytes),
    }
}

/// Writes `name` into `dir` via a temp file + rename so readers never see a half-written file.
fn write_atomic(dir: &Path, name: &str, contents: &str) -> BenchResult<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    fs::write(&tmp, contents)?;
    fs::rename(&tmp, dir.join(name))?;
    Ok(())
}

pub fn write_report(out: &Path, report: &RunReport) -> BenchResult<()> {
    let json = serde_json::to_string_pretty(report).map_err(|e| crate::BenchError::Io(e.into()))?;
    write_atomic(out, "results.json", &json)?;
    let truth = serde_json::to_string_pretty(&report.replay.ground_truth).map_err(|e| crate::BenchError::Io(e.into()))?;
    write_atomic(out, "ground_truth.json", &truth)?;
    write_atomic(out, "summary.md", &render_summary(report))
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn render_summary(report: &RunReport) -> String {
    let r = &report.replay;
    let mut md = String::new();
    let _ = writeln!(md, "# cw-bench ({:?}, seed {})\n", report.tier, report.seed);
    let _ = writeln!(md, "Events: **{}** / target {} (estimated {}, deciles over {}) — stopped: `{}` — {:.1} s\n",
        r.events, report.target_events, r.estimated_events, r.planned_events, r.stopped_reason, report.wall_seconds);
    for c in &r.corpora {
        let _ = writeln!(md, "## Corpus `{}`\n", c.corpus);
        let _ = writeln!(md, "Commits replayed: {}/{} — segments: {} — synthetic: {}\n", c.commits_replayed, c.commits_total, c.segments.len(), report.synthetic_components.join(", "));
        let _ = writeln!(md, "Mix: edit {} · delete {} · cmd {} · planted {} · no-op {} · sessions {}\n", c.mix.real_edit, c.mix.real_delete, c.mix.cmd_noise, c.mix.planted, c.mix.unchanged_noop, c.mix.sessions);
        render_quality(&mut md, c);
    }
    render_storage(&mut md, report);
    render_latency(&mut md, r);
    md
}

fn render_quality(md: &mut String, c: &crate::replay::CorpusOutcome) {
    let (e, q) = (&c.episodes, &c.quality);
    let _ = writeln!(md, "### Quality (planted episodes: {}/{} completed, {} skipped)\n", e.completed, e.planned, e.skipped_unrecorded);
    let _ = writeln!(md, "| Query tier | n | R@1 | R@5 | R@10 | MRR | mean hits |\n|---|---|---|---|---|---|---|");
    let tiers = [("unique".to_string(), &q.unique), ("generic".to_string(), &q.generic)].into_iter();
    let ages = q.generic_by_age.iter().map(|a| (format!("generic age {}/5 (1 = oldest)", a.bucket), &a.score));
    let context = [("generic + file".to_string(), &q.generic_file), ("generic + scope".to_string(), &q.generic_scope)].into_iter();
    let scope_ages = q.generic_scope_by_age.iter().map(|a| (format!("generic + scope age {}/5", a.bucket), &a.score));
    for (name, s) in tiers.chain(ages).chain(context).chain(scope_ages) {
        let _ = writeln!(md, "| {name} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.1} |", s.queries, s.recall_at_1, s.recall_at_5, s.recall_at_10, s.mrr, s.mean_hits);
    }
    let _ = writeln!(md, "\n| Edge | expected | recall | exact | mean precision | top-tier hit | top-tier precision | extras | miss-by-design ok | unexpected |\n|---|---|---|---|---|---|---|---|---|---|");
    for (relation, s) in &q.edges {
        let extras: Vec<String> = s.extras.iter().map(|(k, v)| format!("{k} {v}")).collect();
        let _ = writeln!(md, "| {relation} | {} | {:.2} | {} | {:.2} | {:.2} | {:.2} | {} | {}/{} | {} |", s.expected, s.recall, s.exact, s.mean_precision, s.top_tier_hit, s.top_tier_precision, extras.join(", "), s.correctly_missed, s.miss_by_design, s.unexpected_hit);
    }
    let stolen: Vec<String> = q.fail_resolved_by_other.iter().map(|(k, v)| format!("{k} {v}")).collect();
    let _ = writeln!(md, "\nPlanted failures resolved by another command first: {}\n", if stolen.is_empty() { "none".to_string() } else { stolen.join(", ") });
    let _ = writeln!(md, "| FIXED_BY without noise-resolved episodes | expected | excluded | recall |\n|---|---|---|---|");
    for (relation, s) in &q.fixed_by_excl_noise {
        let recall = if s.expected == 0 { "n/a".to_string() } else { format!("{:.2}", s.recall) };
        let _ = writeln!(md, "| {relation} | {} | {} | {recall} |", s.expected, s.excluded);
    }
    md.push('\n');
}

fn render_storage(md: &mut String, report: &RunReport) {
    let Some(s) = report.replay.storage.last() else { return };
    let b = &report.bytes_per_event;
    let _ = writeln!(md, "## Storage\n\n| Item | Size | Bytes/event |\n|---|---|---|");
    let _ = writeln!(md, "| graph.db | {:.2} MiB | {:.0} |", mib(s.db_bytes), b.db);
    let _ = writeln!(md, "| FTS index | {:.2} MiB | |", mib(s.fts_index_bytes));
    let _ = writeln!(md, "| output excerpts | {:.2} MiB | |", mib(s.output_excerpt_bytes));
    let _ = writeln!(md, "| CAS compressed ({} blobs) | {:.2} MiB | {:.0} |", s.cas_blobs, mib(s.cas_compressed_bytes), b.cas_compressed);
    let _ = writeln!(md, "| CAS on disk (4 KiB est.) | {:.2} MiB | {:.0} |", mib(s.cas_on_disk_estimate_bytes), b.cas_on_disk_estimate);
    let _ = writeln!(md, "| CAS logical unique | {:.2} MiB | |", mib(s.cas_logical_unique_bytes));
    let links: Vec<String> = s.causal_links_by_relation.iter().map(|(k, v)| format!("{k} {v}")).collect();
    let _ = writeln!(md, "\nCausal links: {}\n", links.join(" · "));
}

fn render_latency(md: &mut String, r: &ReplayOutcome) {
    let _ = writeln!(md, "## Latency (µs)\n\n| Op | n | p50 | p95 | p99 | p95 first decile | p95 last decile |\n|---|---|---|---|---|---|---|");
    for (op, lat) in &r.latency {
        let first = lat.by_decile.iter().flatten().next().map_or(0, |p| p.p95_us);
        let last = lat.by_decile.iter().flatten().last().map_or(0, |p| p.p95_us);
        let o = &lat.overall;
        let _ = writeln!(md, "| {op} | {} | {} | {} | {} | {first} | {last} |", o.count, o.p50_us, o.p95_us, o.p99_us);
    }
}
