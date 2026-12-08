//! Scores planted episodes against what cw-core actually built (read-only queries).
//!
//! Retrieval goes through `query_hybrid_search_hits(FtsOnly)`, the call behind MCP
//! `search_causal_memory`. Edges are read straight from `causal_links`.

use std::collections::{BTreeMap, HashSet};

use cw_core::config::SemanticConfig;
use cw_core::query::{query_hybrid_search_hits, HybridMode, SearchKindFilter, SearchQuery};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::episode::EpisodeTruth;
use crate::noise::Runner;
use crate::BenchResult;

/// One end of a causal link: `("file_rev" | "cmd", id)`.
pub type Node = (&'static str, i64);

const SEARCH_LIMIT: usize = 10;
/// Generic retrieval is also reported per age bucket (1 = oldest episodes).
const AGE_BUCKETS: usize = 5;

#[derive(Debug, Clone, Default, Serialize)]
pub struct RetrievalScore {
    pub queries: u64,
    pub recall_at_1: f64,
    pub recall_at_5: f64,
    pub recall_at_10: f64,
    pub mrr: f64,
    /// How many hits the query returned (capped at the limit): a proxy for its difficulty.
    pub mean_hits: f64,
}

/// Generic retrieval for one age bucket; buckets without episodes are left out.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AgeScore {
    /// 1 = oldest fifth of the episodes, 5 = newest.
    pub bucket: usize,
    #[serde(flatten)]
    pub score: RetrievalScore,
}

#[derive(Debug, Default)]
struct RetrievalAcc {
    ranks: Vec<Option<usize>>,
    hits: u64,
}

impl RetrievalAcc {
    fn add(&mut self, rank: Option<usize>, hits: usize) {
        self.ranks.push(rank);
        self.hits += hits as u64;
    }

    fn finish(&self) -> RetrievalScore {
        let n = self.ranks.len().max(1) as f64;
        let within = |k: usize| self.ranks.iter().filter(|r| r.is_some_and(|r| r <= k)).count() as f64 / n;
        let mrr = self.ranks.iter().map(|r| r.map_or(0.0, |r| 1.0 / r as f64)).sum::<f64>() / n;
        RetrievalScore {
            queries: self.ranks.len() as u64,
            recall_at_1: within(1),
            recall_at_5: within(5),
            recall_at_10: within(10),
            mrr,
            mean_hits: self.hits as f64 / n,
        }
    }
}

/// Recall over episodes expected to produce the edge, plus what happened on miss-by-design ones.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EdgeScore {
    pub expected: u64,
    pub found: u64,
    pub recall: f64,
    /// Found edges whose linked set is exactly the ideal one.
    pub exact: u64,
    /// Mean of 1 / |linked set| over found edges (1.0 = no extra links).
    pub mean_precision: f64,
    /// Share of found edges whose ideal link sits in the top-confidence tier of its linked set.
    pub top_tier_hit: f64,
    /// Mean of [ideal in top tier] / |top tier| over found edges: precision a reader gets by
    /// looking only at the highest-confidence links (equals `mean_precision` while confidence is flat).
    pub top_tier_precision: f64,
    /// Extra links in found sets, by origin: `revert_rev`, `planted_other`, `real`, `other_cmd`.
    pub extras: BTreeMap<String, u64>,
    pub miss_by_design: u64,
    pub correctly_missed: u64,
    pub unexpected_hit: u64,
}

/// Linked node ids (ascending) with each one's highest link confidence.
struct Linked {
    ids: Vec<i64>,
    confidence: Vec<f64>,
}

impl Linked {
    fn contains(&self, id: &i64) -> bool {
        self.ids.contains(id)
    }

    /// Ids whose confidence equals the set's maximum (confidences are a few named constants).
    fn top_tier(&self) -> Vec<i64> {
        let max = self.confidence.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        self.ids.iter().zip(&self.confidence).filter(|(_, &c)| (c - max).abs() < 1e-9).map(|(&id, _)| id).collect()
    }
}

/// What cw-core linked for one episode and relation, against the one id the episode planted.
struct Observation<'a> {
    expected: bool,
    linked: &'a Linked,
    ideal: i64,
}

#[derive(Debug, Default)]
struct EdgeAcc {
    score: EdgeScore,
    precision_sum: f64,
    top_hits: u64,
    top_precision_sum: f64,
}

impl EdgeAcc {
    fn add(&mut self, obs: &Observation<'_>, classify: &dyn Fn(i64) -> &'static str) {
        let found = obs.linked.contains(&obs.ideal);
        let s = &mut self.score;
        if !obs.expected {
            s.miss_by_design += 1;
            if found {
                s.unexpected_hit += 1;
            } else {
                s.correctly_missed += 1;
            }
            return;
        }
        s.expected += 1;
        if !found {
            return;
        }
        s.found += 1;
        let ids = &obs.linked.ids;
        s.exact += u64::from(ids.len() == 1);
        self.precision_sum += 1.0 / ids.len() as f64;
        let top = obs.linked.top_tier();
        if top.contains(&obs.ideal) {
            self.top_hits += 1;
            self.top_precision_sum += 1.0 / top.len() as f64;
        }
        for &id in ids.iter().filter(|&&id| id != obs.ideal) {
            *s.extras.entry(classify(id).to_string()).or_insert(0) += 1;
        }
    }

    fn finish(mut self) -> EdgeScore {
        let s = &mut self.score;
        let found = s.found.max(1) as f64;
        s.recall = s.found as f64 / s.expected.max(1) as f64;
        s.mean_precision = self.precision_sum / found;
        s.top_tier_hit = self.top_hits as f64 / found;
        s.top_tier_precision = self.top_precision_sum / found;
        self.score
    }
}

/// FIXED_BY recall with episodes left out when a noise command resolved the planted failure
/// first: noise passes are random, not tied to file contents, so those steals are partly a bench
/// artifact. Raw recall stays in `edges`. An episode a noise command touched is left out even if
/// its own pass is linked too.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ExclNoiseRecall {
    pub expected: u64,
    pub excluded: u64,
    pub found: u64,
    pub recall: f64,
}

impl ExclNoiseRecall {
    fn add(&mut self, stolen_by_noise: bool, found: bool) {
        if stolen_by_noise {
            self.excluded += 1;
            return;
        }
        self.expected += 1;
        self.found += u64::from(found);
    }

    fn finish(mut self) -> Self {
        self.recall = self.found as f64 / self.expected.max(1) as f64;
        self
    }
}

/// `corpora[].quality` (schema 4: adds `generic_file`, `generic_scope*`, `fixed_by_excl_noise`;
/// schema 5: adds `edges.*.top_tier_hit` / `top_tier_precision`).
/// All ground truth is planted: see plan slice 3.
#[derive(Debug, Clone, Default, Serialize)]
pub struct QualityReport {
    pub episodes: u64,
    pub unique: RetrievalScore,
    pub generic: RetrievalScore,
    pub generic_by_age: Vec<AgeScore>,
    /// Generic phrase plus the planted file name: needs multi-term matching, not a contiguous phrase.
    pub generic_file: RetrievalScore,
    /// Generic phrase plus the scope dir shared by many failures: tests ranking among candidates.
    pub generic_scope: RetrievalScore,
    pub generic_scope_by_age: Vec<AgeScore>,
    pub edges: BTreeMap<String, EdgeScore>,
    /// Planted failures that another command resolved first (fingerprint prefix match), by origin.
    pub fail_resolved_by_other: BTreeMap<String, u64>,
    /// `FIXED_BY_cmd` / `FIXED_BY_rev` recall without noise-resolved episodes.
    pub fixed_by_excl_noise: BTreeMap<String, ExclNoiseRecall>,
}

/// Ids of every planted revision and command, to tell planted extras from real ones.
struct PlantedIds {
    revs: HashSet<i64>,
    cmds: HashSet<i64>,
}

#[derive(Default)]
struct Accumulators {
    unique: RetrievalAcc,
    generic: RetrievalAcc,
    by_age: [RetrievalAcc; AGE_BUCKETS],
    generic_file: RetrievalAcc,
    generic_scope: RetrievalAcc,
    scope_by_age: [RetrievalAcc; AGE_BUCKETS],
    edges: BTreeMap<&'static str, EdgeAcc>,
    resolved_by_other: BTreeMap<String, u64>,
    excl_noise: BTreeMap<&'static str, ExclNoiseRecall>,
}

/// Read-only scoring context for one workspace.
pub struct Scorer<'a> {
    pub conn: &'a Connection,
    pub workspace_id: i64,
    pub runner: Runner,
    pub now_ms: i64,
}

impl Scorer<'_> {
    pub fn score(&self, truths: &[EpisodeTruth]) -> BenchResult<QualityReport> {
        let planted = PlantedIds {
            revs: truths.iter().flat_map(|t| [t.h0_rev, t.h1_rev, t.revert_rev, t.h2_rev]).collect(),
            cmds: truths.iter().flat_map(|t| [t.fail_cmd, t.pass_cmd]).collect(),
        };
        let mut acc = Accumulators::default();
        for (i, t) in truths.iter().enumerate() {
            self.score_retrieval(&mut acc, t, i * AGE_BUCKETS / truths.len())?;
            self.score_edges(&mut acc, t, &planted)?;
        }
        Ok(QualityReport {
            episodes: truths.len() as u64,
            unique: acc.unique.finish(),
            generic: acc.generic.finish(),
            generic_by_age: age_scores(&acc.by_age),
            generic_file: acc.generic_file.finish(),
            generic_scope: acc.generic_scope.finish(),
            generic_scope_by_age: age_scores(&acc.scope_by_age),
            edges: acc.edges.into_iter().map(|(k, v)| (k.to_string(), v.finish())).collect(),
            fail_resolved_by_other: acc.resolved_by_other,
            fixed_by_excl_noise: acc.excl_noise.into_iter().map(|(k, v)| (k.to_string(), v.finish())).collect(),
        })
    }

    fn score_retrieval(&self, acc: &mut Accumulators, t: &EpisodeTruth, age_bucket: usize) -> BenchResult<()> {
        let (rank, hits) = self.rank_of(&t.unique_token, t.fail_cmd)?;
        acc.unique.add(rank, hits);
        let (rank, hits) = self.rank_of(generic_phrase(self.runner), t.fail_cmd)?;
        acc.generic.add(rank, hits);
        acc.by_age[age_bucket].add(rank, hits);
        let (rank, hits) = self.rank_of(&file_query(self.runner, &t.rel_path), t.fail_cmd)?;
        acc.generic_file.add(rank, hits);
        let (rank, hits) = self.rank_of(&format!("{} {}", generic_phrase(self.runner), t.scope), t.fail_cmd)?;
        acc.generic_scope.add(rank, hits);
        acc.scope_by_age[age_bucket].add(rank, hits);
        Ok(())
    }

    fn score_edges(&self, acc: &mut Accumulators, t: &EpisodeTruth, planted: &PlantedIds) -> BenchResult<()> {
        let classify = |id: i64| match id {
            _ if id == t.revert_rev => "revert_rev",
            _ if planted.revs.contains(&id) => "planted_other",
            _ => "real",
        };
        let fail = ("cmd", t.fail_cmd);
        let mut add = |relation: &'static str, obs: Observation<'_>, classify: &dyn Fn(i64) -> &'static str| {
            acc.edges.entry(relation).or_default().add(&obs, classify);
        };
        let reverted = self.sources_of("file_rev", ("file_rev", t.revert_rev), "REVERTED")?;
        add("REVERTED", Observation { expected: t.expected.reverted, linked: &reverted, ideal: t.h1_rev }, &classify);
        let fixed_revs = self.sources_of("file_rev", fail, "FIXED_BY")?;
        add("FIXED_BY_rev", Observation { expected: t.expected.fixed_by, linked: &fixed_revs, ideal: t.h2_rev }, &classify);
        let fixers = self.targets_of(fail, "cmd", "FIXED_BY")?;
        add("FIXED_BY_cmd", Observation { expected: t.expected.fixed_by, linked: &fixers, ideal: t.pass_cmd }, &|_| "other_cmd");
        let edited = self.sources_of("file_rev", fail, "EDITED_BEFORE")?;
        add("EDITED_BEFORE", Observation { expected: t.expected.edited_before, linked: &edited, ideal: t.h0_rev }, &classify);
        let mut stolen_by_noise = false;
        for other in fixers.ids.iter().filter(|&&c| c != t.pass_cmd) {
            let origin = if planted.cmds.contains(other) { "planted" } else { "noise" };
            stolen_by_noise |= origin == "noise";
            *acc.resolved_by_other.entry(origin.to_string()).or_insert(0) += 1;
        }
        // A pass over reverted code marks the failure flaky without a link. Only a noise pass can:
        // the planted pass follows H2 (never H0) and other episodes' fingerprints never prefix-match.
        if fixers.ids.is_empty() && self.status_of(t.fail_cmd)? == "resolved_flaky" {
            stolen_by_noise = true;
            *acc.resolved_by_other.entry("noise".to_string()).or_insert(0) += 1;
        }
        if t.expected.fixed_by {
            acc.excl_noise.entry("FIXED_BY_cmd").or_default().add(stolen_by_noise, fixers.contains(&t.pass_cmd));
            acc.excl_noise.entry("FIXED_BY_rev").or_default().add(stolen_by_noise, fixed_revs.contains(&t.h2_rev));
        }
        Ok(())
    }

    /// True when cw-core stored `source -[relation]-> target` in this workspace.
    pub fn has_edge(&self, source: Node, target: Node, relation: &str) -> BenchResult<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM causal_links
                 WHERE workspace_id = ?1 AND source_type = ?2 AND source_id = ?3
                   AND target_type = ?4 AND target_id = ?5 AND relation = ?6
                 LIMIT 1",
                params![self.workspace_id, source.0, source.1, target.0, target.1, relation],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// `source_type` nodes linked to `target` by `relation`, ascending, with their best confidence.
    fn status_of(&self, cmd_id: i64) -> BenchResult<String> {
        Ok(self.conn.query_row("SELECT status FROM command_runs WHERE id = ?1", params![cmd_id], |r| r.get(0))?)
    }

    fn sources_of(&self, source_type: &str, target: Node, relation: &str) -> BenchResult<Linked> {
        let mut stmt = self.conn.prepare(
            "SELECT source_id, MAX(confidence) FROM causal_links
             WHERE workspace_id = ?1 AND source_type = ?2 AND target_type = ?3 AND target_id = ?4 AND relation = ?5
             GROUP BY source_id ORDER BY source_id",
        )?;
        let rows = stmt.query_map(params![self.workspace_id, source_type, target.0, target.1, relation], |r| Ok((r.get(0)?, r.get(1)?)))?;
        collect_linked(rows)
    }

    /// `target_type` nodes `source` links to by `relation`, ascending, with their best confidence.
    fn targets_of(&self, source: Node, target_type: &str, relation: &str) -> BenchResult<Linked> {
        let mut stmt = self.conn.prepare(
            "SELECT target_id, MAX(confidence) FROM causal_links
             WHERE workspace_id = ?1 AND source_type = ?2 AND source_id = ?3 AND target_type = ?4 AND relation = ?5
             GROUP BY target_id ORDER BY target_id",
        )?;
        let rows = stmt.query_map(params![self.workspace_id, source.0, source.1, target_type, relation], |r| Ok((r.get(0)?, r.get(1)?)))?;
        collect_linked(rows)
    }

    /// 1-based rank of the failing command among the search hits, and how many hits came back.
    fn rank_of(&self, keyword: &str, fail_cmd: i64) -> BenchResult<(Option<usize>, usize)> {
        let query = SearchQuery { keyword, limit: SEARCH_LIMIT, since_hours: None, now_ms: self.now_ms, kind: SearchKindFilter::All };
        let result = query_hybrid_search_hits(self.conn, self.workspace_id, &query, &SemanticConfig::default(), HybridMode::FtsOnly)?;
        let rank = result.hits.iter().position(|h| h.entity_type == "cmd" && h.entity_id == fail_cmd).map(|p| p + 1);
        Ok((rank, result.hits.len()))
    }
}

fn collect_linked(rows: impl Iterator<Item = rusqlite::Result<(i64, f64)>>) -> BenchResult<Linked> {
    let (ids, confidence) = rows.collect::<Result<Vec<_>, _>>()?.into_iter().unzip();
    Ok(Linked { ids, confidence })
}

fn age_scores(buckets: &[RetrievalAcc; AGE_BUCKETS]) -> Vec<AgeScore> {
    buckets
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.ranks.is_empty())
        .map(|(i, a)| AgeScore { bucket: i + 1, score: a.finish() })
        .collect()
}

/// Generic phrase plus the file name with its extension: the bare stem `__cwb_ep1` is a
/// substring of `__cwb_ep10`..`19` and would match their failures too.
pub fn file_query(runner: Runner, rel_path: &str) -> String {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    format!("{} {file_name}", generic_phrase(runner))
}

/// The error phrase planted and noise failures share for a runner (see `noise.rs`, `episode.rs`).
pub fn generic_phrase(runner: Runner) -> &'static str {
    match runner {
        Runner::Cargo => "mismatched types",
        Runner::Npm => "AssertionError",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(linked: &Linked, ideal: i64) -> Observation<'_> {
        Observation { expected: true, linked, ideal }
    }

    #[test]
    fn top_tier_scores_only_the_highest_confidence_links() {
        let tiered = Linked { ids: vec![1, 2, 3, 4], confidence: vec![0.3, 1.0, 0.6, 0.3] };
        let flat = Linked { ids: vec![1, 2], confidence: vec![1.0, 1.0] };
        let buried = Linked { ids: vec![1, 2], confidence: vec![1.0, 0.3] };
        let mut acc = EdgeAcc::default();
        acc.add(&obs(&tiered, 2), &|_| "real");
        acc.add(&obs(&flat, 2), &|_| "real");
        acc.add(&obs(&buried, 2), &|_| "real");
        let s = acc.finish();
        assert_eq!(s.found, 3);
        assert!((s.mean_precision - (0.25 + 0.5 + 0.5) / 3.0).abs() < 1e-9);
        assert!((s.top_tier_hit - 2.0 / 3.0).abs() < 1e-9);
        assert!((s.top_tier_precision - (1.0 + 0.5 + 0.0) / 3.0).abs() < 1e-9);
    }
}
