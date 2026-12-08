//! Pure rules that decide which revisions become causal-link sources, kept apart from the SQL in
//! `graph.rs` so they can be unit-tested.

use std::collections::{HashMap, HashSet};

/// The failing command's output names the revision's path.
pub(crate) const TIER_MENTIONED: f64 = 1.0;
/// Same work session as the failing command, path not named.
pub(crate) const TIER_SAME_SESSION: f64 = 0.6;
/// Anything else in the window: kept for recall, ranked last.
pub(crate) const TIER_OTHER: f64 = 0.3;

/// What a failing command tells about which revisions likely matter to it.
pub(crate) struct FailContext {
    /// Normalized paths named in the command's errors and output.
    pub mentioned: Vec<String>,
    pub session_id: Option<i64>,
}

/// True when a path named in output refers to a stored revision path (either may be partial).
pub(crate) fn path_refers_to(rel_path: &str, mentioned: &str) -> bool {
    rel_path == mentioned
        || rel_path.ends_with(&format!("/{mentioned}"))
        || mentioned.ends_with(&format!("/{rel_path}"))
}

/// Confidence of a `revision -> failing command` link (`EDITED_BEFORE`, `FIXED_BY`).
pub(crate) fn rev_tier(rel_path: &str, rev_session: Option<i64>, fail: &FailContext) -> f64 {
    if fail.mentioned.iter().any(|m| path_refers_to(rel_path, m)) {
        TIER_MENTIONED
    } else if rev_session.is_some() && rev_session == fail.session_id {
        TIER_SAME_SESSION
    } else {
        TIER_OTHER
    }
}

/// A revision between a failing command and the command that later passed, in `seq` order.
#[derive(Debug, Clone)]
pub(crate) struct FixCandidate {
    pub id: i64,
    pub rel_path: String,
    pub session_id: Option<i64>,
    pub prev_blob_hash: Option<String>,
    pub new_blob_hash: Option<String>,
    /// Undone by a later revert, or written by a command (`PRODUCED_BY`): never a fix itself.
    pub excluded: bool,
}

/// Revisions that can have fixed the failure: per path, drop every revision up to and including
/// the last one that brought the file back to its content before the window. A path that ends
/// where it started contributes nothing. Unknown hashes (`None`) never compare equal.
pub(crate) fn net_effective_revs(candidates: &[FixCandidate]) -> HashSet<i64> {
    let mut baseline: HashMap<&str, Option<&str>> = HashMap::new();
    let mut last_return: HashMap<&str, usize> = HashMap::new();
    for (i, c) in candidates.iter().enumerate() {
        let base = *baseline.entry(&c.rel_path).or_insert(c.prev_blob_hash.as_deref());
        if base.is_some() && c.new_blob_hash.as_deref() == base {
            last_return.insert(&c.rel_path, i);
        }
    }
    candidates
        .iter()
        .enumerate()
        .filter(|(i, c)| !c.excluded && last_return.get(c.rel_path.as_str()).is_none_or(|&r| *i > r))
        .map(|(_, c)| c.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev(id: i64, path: &str, prev: Option<&str>, new: Option<&str>) -> FixCandidate {
        FixCandidate {
            id,
            rel_path: path.to_string(),
            session_id: None,
            prev_blob_hash: prev.map(str::to_string),
            new_blob_hash: new.map(str::to_string),
            excluded: false,
        }
    }

    fn effective(revs: &[FixCandidate]) -> Vec<i64> {
        let mut ids: Vec<i64> = net_effective_revs(revs).into_iter().collect();
        ids.sort_unstable();
        ids
    }

    fn reverted(mut c: FixCandidate) -> FixCandidate {
        c.excluded = true;
        c
    }

    #[test]
    fn keeps_only_the_fix_after_a_revert_to_baseline() {
        // H1 (reverted) → revert to H0 → unrelated edit → H2.
        let revs = [
            reverted(rev(1, "a.rs", Some("h0"), Some("h1"))),
            rev(2, "a.rs", Some("h1"), Some("h0")),
            rev(3, "b.rs", Some("x0"), Some("x1")),
            rev(4, "a.rs", Some("h0"), Some("h2")),
        ];
        assert_eq!(effective(&revs), vec![3, 4]);
    }

    #[test]
    fn drops_a_path_that_ends_where_it_started() {
        let revs = [rev(1, "a.rs", Some("h0"), Some("h1")), rev(2, "a.rs", Some("h1"), Some("h0"))];
        assert!(effective(&revs).is_empty());
    }

    #[test]
    fn keeps_edits_after_the_last_return() {
        // A → B → A → C: only the move to C is a net change.
        let revs = [
            rev(1, "a.rs", Some("A"), Some("B")),
            rev(2, "a.rs", Some("B"), Some("A")),
            rev(3, "a.rs", Some("A"), Some("C")),
        ];
        assert_eq!(effective(&revs), vec![3]);
    }

    #[test]
    fn unknown_hashes_never_count_as_a_return() {
        // Created then deleted: both ends unknown, so nothing is dropped.
        let revs = [rev(1, "new.rs", None, Some("n1")), rev(2, "new.rs", Some("n1"), None)];
        assert_eq!(effective(&revs), vec![1, 2]);
    }

    #[test]
    fn excluded_revisions_still_shape_the_baseline() {
        // The first revision is excluded but its prev hash is the path's starting point.
        let revs = [reverted(rev(1, "a.rs", Some("h0"), Some("h1"))), rev(2, "a.rs", Some("h1"), Some("h0"))];
        assert!(effective(&revs).is_empty());
    }

    #[test]
    fn tiers_rank_named_paths_then_session_then_the_rest() {
        let fail = FailContext { mentioned: vec!["src/app.js".into(), "lib.rs".into()], session_id: Some(7) };
        assert_eq!(rev_tier("web/src/app.js", Some(1), &fail), TIER_MENTIONED);
        assert_eq!(rev_tier("crates/core/lib.rs", None, &fail), TIER_MENTIONED);
        assert_eq!(rev_tier("src/other.js", Some(7), &fail), TIER_SAME_SESSION);
        assert_eq!(rev_tier("src/other.js", Some(1), &fail), TIER_OTHER);
        // No session on either side is not "the same session".
        let detached = FailContext { mentioned: Vec::new(), session_id: None };
        assert_eq!(rev_tier("src/other.js", None, &detached), TIER_OTHER);
    }

    #[test]
    fn partial_paths_match_only_on_segment_boundaries() {
        assert!(path_refers_to("src/app.js", "app.js"));
        assert!(!path_refers_to("src/myapp.js", "app.js"));
    }
}
