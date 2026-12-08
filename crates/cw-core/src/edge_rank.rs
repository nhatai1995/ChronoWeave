//! Pure rules that decide which revisions become causal-link sources, kept apart from the SQL in
//! `graph.rs` so they can be unit-tested.

use std::collections::HashMap;

/// A revision between a failing command and the command that later passed, in `seq` order.
#[derive(Debug, Clone)]
pub(crate) struct FixCandidate {
    pub id: i64,
    pub rel_path: String,
    pub prev_blob_hash: Option<String>,
    pub new_blob_hash: Option<String>,
    /// Undone by a later revert, or written by a command (`PRODUCED_BY`): never a fix itself.
    pub excluded: bool,
}

/// Revisions that can have fixed the failure: per path, drop every revision up to and including
/// the last one that brought the file back to its content before the window. A path that ends
/// where it started contributes nothing. Unknown hashes (`None`) never compare equal.
pub(crate) fn net_effective_revs(candidates: &[FixCandidate]) -> Vec<i64> {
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
            prev_blob_hash: prev.map(str::to_string),
            new_blob_hash: new.map(str::to_string),
            excluded: false,
        }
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
        assert_eq!(net_effective_revs(&revs), vec![3, 4]);
    }

    #[test]
    fn drops_a_path_that_ends_where_it_started() {
        let revs = [rev(1, "a.rs", Some("h0"), Some("h1")), rev(2, "a.rs", Some("h1"), Some("h0"))];
        assert!(net_effective_revs(&revs).is_empty());
    }

    #[test]
    fn keeps_edits_after_the_last_return() {
        // A → B → A → C: only the move to C is a net change.
        let revs = [
            rev(1, "a.rs", Some("A"), Some("B")),
            rev(2, "a.rs", Some("B"), Some("A")),
            rev(3, "a.rs", Some("A"), Some("C")),
        ];
        assert_eq!(net_effective_revs(&revs), vec![3]);
    }

    #[test]
    fn unknown_hashes_never_count_as_a_return() {
        // Created then deleted: both ends unknown, so nothing is dropped.
        let revs = [rev(1, "new.rs", None, Some("n1")), rev(2, "new.rs", Some("n1"), None)];
        assert_eq!(net_effective_revs(&revs), vec![1, 2]);
    }

    #[test]
    fn excluded_revisions_still_shape_the_baseline() {
        // The first revision is excluded but its prev hash is the path's starting point.
        let revs = [reverted(rev(1, "a.rs", Some("h0"), Some("h1"))), rev(2, "a.rs", Some("h1"), Some("h0"))];
        assert!(net_effective_revs(&revs).is_empty());
    }
}
