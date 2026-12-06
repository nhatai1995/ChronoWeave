use std::path::Path;

use rusqlite::{params, Connection, TransactionBehavior};

/// Opens a SQLite database and applies all required per-connection PRAGMAs.
///
/// Only `journal_mode = WAL` persists in the database file; `synchronous`,
/// `foreign_keys`, `busy_timeout`, and `secure_delete` must be re-applied on
/// every new connection.
pub fn open_db(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let conn = Connection::open(path)?;

    let current_mode: String =
        conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !current_mode.eq_ignore_ascii_case("wal") {
        let _: String = conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    }

    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 3000;
         PRAGMA secure_delete = ON;",
    )?;

    Ok(conn)
}

/// Initializes the M0 spike schema (WAL + FTS5 trigram + secure-delete).
pub fn init_spike_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta_seq (
            id       INTEGER PRIMARY KEY CHECK (id = 1),
            next_seq INTEGER NOT NULL DEFAULT 1
        );
        INSERT OR IGNORE INTO meta_seq (id, next_seq) VALUES (1, 1);

        CREATE TABLE IF NOT EXISTS workspaces (
            id             INTEGER PRIMARY KEY,
            root_path      TEXT NOT NULL UNIQUE,
            current_branch TEXT,
            paused         INTEGER NOT NULL DEFAULT 0,
            created_at     INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS file_revisions (
            id                 INTEGER PRIMARY KEY,
            workspace_id       INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
            session_id         INTEGER,
            seq                INTEGER NOT NULL,
            source             TEXT NOT NULL,
            agent_session_id   TEXT,
            rel_path           TEXT NOT NULL,
            prev_blob_hash     TEXT,
            new_blob_hash      TEXT,
            lines_added        INTEGER NOT NULL DEFAULT 0,
            lines_removed      INTEGER NOT NULL DEFAULT 0,
            event_kind         TEXT NOT NULL,
            reverted_by_rev_id INTEGER,
            created_at         INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_revisions_ws_time
            ON file_revisions(workspace_id, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_revisions_ws_path
            ON file_revisions(workspace_id, rel_path, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_revisions_ws_hash
            ON file_revisions(workspace_id, rel_path, new_blob_hash);
        CREATE INDEX IF NOT EXISTS idx_revisions_ws_prev_hash
            ON file_revisions(workspace_id, rel_path, prev_blob_hash);

        CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
            workspace_id UNINDEXED,
            entity_type UNINDEXED,
            entity_id UNINDEXED,
            content,
            tokenize = 'trigram'
        );

        INSERT INTO memory_fts(memory_fts, rank) VALUES('secure-delete', 1);",
    )?;

    Ok(())
}

/// Allocates the next monotonic sequence number inside a `BEGIN IMMEDIATE` transaction.
pub fn allocate_seq_immediate(conn: &mut Connection) -> rusqlite::Result<i64> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let seq: i64 = tx.query_row("SELECT next_seq FROM meta_seq WHERE id = 1", [], |row| {
        row.get(0)
    })?;
    tx.execute("UPDATE meta_seq SET next_seq = ?1 WHERE id = 1", params![seq + 1])?;
    tx.commit()?;
    Ok(seq)
}

/// Searches `memory_fts` using quoted FTS5 trigram matching for keywords >= 3 chars,
/// falling back to escaped `LIKE` for shorter keywords.
pub fn search_memory(
    conn: &Connection,
    workspace_id: i64,
    keyword: &str,
) -> rusqlite::Result<Vec<(String, i64, String)>> {
    let trimmed = keyword.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if trimmed.chars().count() < 3 {
        let escaped_like = trimmed
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped_like}%");
        let mut stmt = conn.prepare(
            "SELECT entity_type, entity_id, content
             FROM memory_fts
             WHERE workspace_id = ?1 AND content LIKE ?2 ESCAPE '\\'",
        )?;
        let rows = stmt.query_map(params![workspace_id, pattern], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        return rows.collect();
    }

    let quoted = format!("\"{}\"", trimmed.replace('"', "\"\""));
    let mut stmt = conn.prepare(
        "SELECT entity_type, entity_id, content
         FROM memory_fts
         WHERE workspace_id = ?1 AND memory_fts MATCH ?2",
    )?;
    let rows = stmt.query_map(params![workspace_id, quoted], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    rows.collect()
}

/// Removes an indexed entity from `memory_fts`, optimizes FTS5 segments, and truncates WAL.
pub fn forget_memory_entity(
    conn: &Connection,
    workspace_id: i64,
    entity_type: &str,
    entity_id: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM memory_fts
         WHERE workspace_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
        params![workspace_id, entity_type, entity_id],
    )?;
    conn.execute_batch(
        "INSERT INTO memory_fts(memory_fts) VALUES('optimize');
         PRAGMA wal_checkpoint(TRUNCATE);",
    )?;
    Ok(())
}
