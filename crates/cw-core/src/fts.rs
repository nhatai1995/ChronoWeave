//! Multi-term FTS5 matching behind `db::search_memory_filtered`.
//!
//! A query is split into terms (a `"quoted phrase"` stays one term). Every term must match
//! first (AND, newest-first); only when nothing matches does it fall back to any term (OR),
//! ranked by how many terms a row holds, then newest-first.
//! bm25 is not used: on a trigram index it mostly rewards short rows, and RRF(bm25, recency)
//! with k = 60 is so flat at the top that it degenerates to recency.

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection};

/// `(entity_type, entity_id, content)` as returned by the memory search functions.
pub(crate) type MemoryRow = (String, i64, String);

/// Upper bound on terms per query, to bound MATCH cost.
const MAX_TERMS: usize = 8;
/// The trigram tokenizer cannot match a term shorter than this.
const MIN_TERM_CHARS: usize = 3;

/// Pushed-down filters shared by every MATCH run.
pub(crate) struct FtsFilter<'a> {
    pub workspace_id: i64,
    pub entity_type: Option<&'a str>,
    pub since_ms: Option<i64>,
    pub limit: i64,
}

/// `FROM … WHERE …` shared by both rankings; binds ?1 workspace, ?2 MATCH, ?3 kind, ?4 since.
const FILTERED_HITS: &str = "FROM memory_fts
     LEFT JOIN file_revisions r
       ON memory_fts.entity_type = 'file_rev'
      AND r.workspace_id = memory_fts.workspace_id
      AND r.id = memory_fts.entity_id
     LEFT JOIN command_runs c
       ON memory_fts.entity_type = 'cmd'
      AND c.workspace_id = memory_fts.workspace_id
      AND c.id = memory_fts.entity_id
     LEFT JOIN handoffs h
       ON memory_fts.entity_type = 'handoff'
      AND h.workspace_id = memory_fts.workspace_id
      AND h.id = memory_fts.entity_id
     WHERE memory_fts.workspace_id = ?1
       AND memory_fts MATCH ?2
       AND (?3 IS NULL OR memory_fts.entity_type = ?3)
       AND (?4 IS NULL OR COALESCE(r.created_at, c.created_at, h.created_at) >= ?4)";

/// Splits `query` on whitespace into at most `MAX_TERMS` terms of >= 3 chars.
/// `"…"` keeps a phrase together; an unclosed quote is dropped and the rest split as words.
/// If every word is too short but the whole query is not (`ab cd`), the whole query is one
/// phrase term, as before splitting existed. Empty only when the query is under 3 chars.
pub(crate) fn split_query_terms(query: &str) -> Vec<String> {
    let terms = split_long_words(query);
    let whole = query.trim();
    if terms.is_empty() && whole.chars().count() >= MIN_TERM_CHARS {
        return vec![whole.to_string()];
    }
    terms
}

fn split_long_words(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut rest = query;
    while let Some(start) = rest.find('"') {
        terms.extend(rest[..start].split_whitespace().map(str::to_string));
        let after = &rest[start + 1..];
        match after.find('"') {
            Some(end) => {
                terms.push(after[..end].trim().to_string());
                rest = &after[end + 1..];
            }
            None => rest = after,
        }
    }
    terms.extend(rest.split_whitespace().map(str::to_string));
    terms.retain(|t| t.chars().count() >= MIN_TERM_CHARS);
    terms.truncate(MAX_TERMS);
    terms
}

/// Joins quoted terms with `joiner` (`" AND "` / `" OR "`); quoting neutralises FTS5 syntax.
fn build_fts_match(terms: &[String], joiner: &str) -> String {
    terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(joiner)
}

/// AND over all terms newest-first; if empty and there are >= 2 terms, OR ranked by coverage.
pub(crate) fn search_terms(
    conn: &Connection,
    filter: &FtsFilter<'_>,
    terms: &[String],
) -> rusqlite::Result<Vec<MemoryRow>> {
    let all = run_match(conn, filter, &build_fts_match(terms, " AND "), &[])?;
    if !all.is_empty() || terms.len() < 2 {
        return Ok(all);
    }
    run_match(conn, filter, &build_fts_match(terms, " OR "), terms)
}

/// Runs one MATCH newest-first. With `coverage_terms`, rows holding more of them sort first;
/// counting uses escaped LIKE (?6..). LIKE folds ASCII case only while trigram folds Unicode,
/// so a non-ASCII case mismatch can under-count coverage; it only affects OR ordering.
fn run_match(
    conn: &Connection,
    filter: &FtsFilter<'_>,
    fts_match: &str,
    coverage_terms: &[String],
) -> rusqlite::Result<Vec<MemoryRow>> {
    let coverage: Vec<String> = (0..coverage_terms.len())
        .map(|i| format!("(memory_fts.content LIKE ?{} ESCAPE '\\')", i + 6))
        .collect();
    let coverage_order = if coverage.is_empty() {
        String::new()
    } else {
        format!("{} DESC, ", coverage.join(" + "))
    };
    let sql = format!(
        "SELECT memory_fts.entity_type, memory_fts.entity_id, memory_fts.content
         {FILTERED_HITS}
         ORDER BY {coverage_order}COALESCE(r.created_at, c.created_at, h.created_at) DESC,
                  memory_fts.rowid DESC
         LIMIT ?5"
    );
    let mut values = vec![
        Value::Integer(filter.workspace_id),
        Value::Text(fts_match.to_string()),
        filter
            .entity_type
            .map_or(Value::Null, |t| Value::Text(t.to_string())),
        filter.since_ms.map_or(Value::Null, Value::Integer),
        Value::Integer(filter.limit),
    ];
    values.extend(coverage_terms.iter().map(|t| Value::Text(like_pattern(t))));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(values), |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    rows.collect()
}

/// `%term%` with `\`, `%`, `_` escaped for `LIKE … ESCAPE '\'`.
fn like_pattern(term: &str) -> String {
    let escaped = term
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn splits_words_and_keeps_quoted_phrase() {
        assert_eq!(
            split_query_terms(r#"AssertionError "mismatched types" src/a.rs"#),
            s(&["AssertionError", "mismatched types", "src/a.rs"])
        );
    }

    #[test]
    fn unclosed_quote_is_dropped_and_rest_split() {
        assert_eq!(
            split_query_terms(r#"panic "left right"#),
            s(&["panic", "left", "right"])
        );
    }

    #[test]
    fn drops_terms_shorter_than_trigram() {
        assert_eq!(split_query_terms("db ab error"), s(&["error"]));
        assert!(split_query_terms(" db ").is_empty());
        assert!(split_query_terms(r#""""#).is_empty());
    }

    #[test]
    fn all_short_words_fall_back_to_whole_query_phrase() {
        assert_eq!(split_query_terms("  ab cd "), s(&["ab cd"]));
    }

    #[test]
    fn caps_term_count() {
        let q = (0..20)
            .map(|i| format!("term{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(split_query_terms(&q).len(), MAX_TERMS);
    }

    struct Db {
        _tmp: tempfile::TempDir,
        conn: Connection,
        ws: i64,
    }

    fn db() -> Db {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut conn = crate::db::open_db(&tmp.path().join("fts.db")).unwrap();
        crate::db::init_db(&mut conn).unwrap();
        let ws = crate::db::register_workspace(&mut conn, "/tmp/fts-repo", None, 1).unwrap();
        Db {
            _tmp: tmp,
            conn,
            ws,
        }
    }

    /// Inserts an ok command run indexed with `text`, created at `ts`; returns its id.
    fn add_cmd(d: &Db, text: &str, ts: i64) -> i64 {
        d.conn
            .execute(
                "INSERT INTO command_runs
                 (workspace_id, session_id, seq, source, agent_session_id, shell_session_id,
                  command_redacted, command_fingerprint, cwd, exit_code, started_at, ended_at,
                  duration_ms, output_excerpt, extracted_errors, status, created_at)
                 VALUES (?1, NULL, ?2, 'bash', NULL, NULL, ?3, 'fp', '/tmp', 0, ?2, ?2, 1, NULL, NULL, 'ok', ?2)",
                rusqlite::params![d.ws, ts, text],
            )
            .unwrap();
        let id = d.conn.last_insert_rowid();
        d.conn
            .execute(
                "INSERT INTO memory_fts (workspace_id, entity_type, entity_id, content) VALUES (?1, 'cmd', ?2, ?3)",
                rusqlite::params![d.ws, id, text],
            )
            .unwrap();
        id
    }

    fn add_handoff(d: &Db, text: &str, ts: i64) {
        d.conn
            .execute(
                "INSERT INTO handoffs (workspace_id, branch, authored_by, goal, status, next_steps, created_at)
                 VALUES (?1, NULL, 'test', ?2, 'done', '', ?3)",
                rusqlite::params![d.ws, text, ts],
            )
            .unwrap();
        let id = d.conn.last_insert_rowid();
        d.conn
            .execute(
                "INSERT INTO memory_fts (workspace_id, entity_type, entity_id, content) VALUES (?1, 'handoff', ?2, ?3)",
                rusqlite::params![d.ws, id, text],
            )
            .unwrap();
    }

    #[test]
    fn kind_and_since_filters_apply_before_limit_on_and_and_or() {
        let d = db();
        let target = add_cmd(&d, "alpha beta target", 10);
        // Better-covered but older than `since`, and newer rows of another kind.
        add_cmd(&d, "alpha beta gamma old", 5);
        for ts in [20, 30, 40] {
            add_handoff(&d, "alpha beta gamma newer", ts);
        }
        for query in ["alpha beta", "alpha beta gamma zzzz"] {
            let hits =
                crate::db::search_memory_filtered(&d.conn, d.ws, query, Some("cmd"), Some(8), 1)
                    .unwrap();
            let got: Vec<i64> = hits.into_iter().map(|(_, id, _)| id).collect();
            assert_eq!(got, vec![target], "query {query:?}");
        }
    }

    fn ids(d: &Db, query: &str) -> Vec<i64> {
        crate::db::search_memory_filtered(&d.conn, d.ws, query, None, None, 50)
            .unwrap()
            .into_iter()
            .map(|(_, id, _)| id)
            .collect()
    }

    #[test]
    fn and_matches_non_contiguous_terms_newest_first() {
        let d = db();
        let a_old = add_cmd(&d, "AssertionError at src/a.rs line 3", 10);
        add_cmd(&d, "AssertionError at src/b.rs line 3", 20);
        let a_new = add_cmd(&d, "src/a.rs: AssertionError raised", 30);
        assert_eq!(ids(&d, "AssertionError a.rs"), vec![a_new, a_old]);
        // A single phrase-like query still matches as before.
        assert_eq!(ids(&d, "\"src/a.rs line\""), vec![a_old]);
    }

    #[test]
    fn or_fallback_puts_rows_with_more_terms_first_then_newest() {
        let d = db();
        let both_old = add_cmd(&d, "alpha beta old", 10);
        let alpha_mid = add_cmd(&d, "alpha only mid", 20);
        let beta_new = add_cmd(&d, "BETA only new", 30);
        add_cmd(&d, "unrelated row", 40);
        // `zzzz` is never indexed, so AND finds nothing and OR takes over.
        assert_eq!(
            ids(&d, "alpha beta zzzz"),
            vec![both_old, beta_new, alpha_mid]
        );
    }

    #[test]
    fn single_term_with_no_match_does_not_fall_back() {
        let d = db();
        add_cmd(&d, "alpha", 10);
        assert!(ids(&d, "zzzz").is_empty());
    }

    #[test]
    fn coverage_like_escapes_wildcards() {
        let d = db();
        let literal = add_cmd(&d, "rate 100% done", 10);
        let other = add_cmd(&d, "rate 1000 done", 20);
        // AND on "100%" matches only the literal row; OR coverage must not treat `%` as wildcard.
        assert_eq!(ids(&d, "100% rate zzzz"), vec![literal, other]);
    }

    #[test]
    fn fts_syntax_is_quoted_away() {
        let terms = split_query_terms(r#"* - OR "E0308""#);
        assert_eq!(terms, s(&["E0308"]));
        assert_eq!(
            build_fts_match(&s(&["a\"b", "NEAR"]), " AND "),
            r#""a""b" AND "NEAR""#
        );
    }
}
