use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};

use crate::cas::CasStore;

pub const SCHEMA_VERSION: i64 = 2;

const SCHEMA_V1_SQL: &str = "
CREATE TABLE IF NOT EXISTS meta_seq (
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

CREATE TABLE IF NOT EXISTS work_sessions (
    id               INTEGER PRIMARY KEY,
    workspace_id     INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    client           TEXT,
    agent_session_id TEXT,
    branch           TEXT,
    started_at       INTEGER NOT NULL,
    last_active_at   INTEGER NOT NULL,
    auto_summary     TEXT
);

CREATE TABLE IF NOT EXISTS file_revisions (
    id                 INTEGER PRIMARY KEY,
    workspace_id       INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    session_id         INTEGER REFERENCES work_sessions(id),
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

CREATE TABLE IF NOT EXISTS command_runs (
    id                  INTEGER PRIMARY KEY,
    workspace_id        INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    session_id          INTEGER REFERENCES work_sessions(id),
    seq                 INTEGER NOT NULL,
    source              TEXT NOT NULL,
    agent_session_id    TEXT,
    shell_session_id    TEXT,
    command_redacted    TEXT NOT NULL,
    command_fingerprint TEXT NOT NULL,
    cwd                 TEXT NOT NULL,
    exit_code           INTEGER,
    started_at          INTEGER NOT NULL,
    ended_at            INTEGER,
    duration_ms         INTEGER NOT NULL DEFAULT 0,
    output_excerpt      TEXT,
    extracted_errors    TEXT,
    status              TEXT NOT NULL,
    created_at          INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS causal_links (
    id              INTEGER PRIMARY KEY,
    workspace_id    INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    source_type     TEXT NOT NULL,
    source_id       INTEGER NOT NULL,
    target_type     TEXT NOT NULL,
    target_id       INTEGER NOT NULL,
    relation        TEXT NOT NULL,
    confidence      REAL NOT NULL DEFAULT 1.0,
    created_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS handoffs (
    id              INTEGER PRIMARY KEY,
    workspace_id    INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    branch          TEXT,
    authored_by     TEXT NOT NULL,
    goal            TEXT NOT NULL,
    status          TEXT NOT NULL,
    next_steps      TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS checkpoints (
    id              INTEGER PRIMARY KEY,
    workspace_id    INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    label           TEXT NOT NULL,
    manifest_hash   TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_revisions_ws_time      ON file_revisions(workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_revisions_ws_path      ON file_revisions(workspace_id, rel_path, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_revisions_ws_hash      ON file_revisions(workspace_id, rel_path, new_blob_hash);
CREATE INDEX IF NOT EXISTS idx_revisions_ws_prev_hash ON file_revisions(workspace_id, rel_path, prev_blob_hash);
CREATE INDEX IF NOT EXISTS idx_commands_ws_time       ON command_runs(workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_commands_ws_fp         ON command_runs(workspace_id, command_fingerprint, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_links_source           ON causal_links(workspace_id, source_type, source_id);
CREATE INDEX IF NOT EXISTS idx_links_target           ON causal_links(workspace_id, target_type, target_id);

CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
    workspace_id UNINDEXED,
    entity_type UNINDEXED,
    entity_id UNINDEXED,
    content,
    tokenize = 'trigram'
);

INSERT INTO memory_fts(memory_fts, rank) VALUES('secure-delete', 1);
PRAGMA user_version = 1;
";

const SCHEMA_V2_SQL: &str = "
CREATE TABLE IF NOT EXISTS memory_embeddings (
    workspace_id  INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    entity_type   TEXT NOT NULL,
    entity_id     INTEGER NOT NULL,
    model         TEXT NOT NULL,
    content_hash  TEXT NOT NULL,
    dim           INTEGER NOT NULL,
    vector        BLOB NOT NULL,
    created_at    INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, entity_type, entity_id, model)
);
CREATE INDEX IF NOT EXISTS idx_embeddings_ws_model ON memory_embeddings(workspace_id, model);
PRAGMA user_version = 2;
";

#[derive(Debug, Clone)]
pub struct NewFileRevision<'a> {
    pub workspace_id: i64,
    pub session_id: Option<i64>,
    pub source: &'a str,
    pub agent_session_id: Option<&'a str>,
    pub rel_path: &'a str,
    pub prev_blob_hash: Option<&'a str>,
    pub new_blob_hash: Option<&'a str>,
    pub lines_added: i64,
    pub lines_removed: i64,
    pub event_kind: &'a str,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRevision {
    pub id: i64,
    pub seq: i64,
    pub reverted_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgetReport {
    pub unreferenced_hashes: Vec<String>,
    pub deleted_blobs: usize,
    pub checkpoint_completed: bool,
    pub wal_busy: bool,
}

#[derive(Debug)]
pub enum ForgetError {
    Sql(rusqlite::Error),
    Io(io::Error),
}

impl fmt::Display for ForgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(e) => write!(f, "sqlite error: {e}"),
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for ForgetError {}

impl From<rusqlite::Error> for ForgetError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sql(err)
    }
}

impl From<io::Error> for ForgetError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Normalizes a workspace-relative path (`\` -> `/`, strips `./`, case-folds on Windows).
pub fn normalize_rel_path(rel_path: &str) -> String {
    let joined = rel_path
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/");

    #[cfg(windows)]
    {
        joined.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        joined
    }
}

/// Opens a SQLite database and sets `busy_timeout` immediately after `Connection::open`
/// before touching `journal_mode`, then applies all per-connection PRAGMAs.
pub fn open_db(path: &Path) -> rusqlite::Result<Connection> {
    open_db_with_timeout(path, 5000)
}

pub fn open_db_with_timeout(path: &Path, busy_timeout_ms: u64) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    ensure_wal_mode_with_retry(&conn)?;

    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA secure_delete = ON;",
    )?;

    Ok(conn)
}

fn ensure_wal_mode_with_retry(conn: &Connection) -> rusqlite::Result<()> {
    for attempt in 0..8 {
        match conn.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0)) {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(_) => {
                match conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| {
                    r.get::<_, String>(0)
                }) {
                    Ok(_) => return Ok(()),
                    Err(rusqlite::Error::SqliteFailure(err, _))
                        if err.code == ErrorCode::DatabaseBusy && attempt < 7 => {}
                    Err(e) => return Err(e),
                }
            }
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == ErrorCode::DatabaseBusy && attempt < 7 => {}
            Err(e) => return Err(e),
        }
        std::thread::sleep(Duration::from_millis(15 * (attempt as u64 + 1)));
    }
    Ok(())
}

/// Executes `f` inside a `BEGIN IMMEDIATE` transaction with bounded retry on `SQLITE_BUSY`.
pub fn with_immediate_tx<T, E>(
    conn: &mut Connection,
    mut f: impl FnMut(&Transaction<'_>) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    for attempt in 0..4 {
        match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(tx) => {
                let out = f(&tx)?;
                tx.commit()?;
                return Ok(out);
            }
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == ErrorCode::DatabaseBusy && attempt < 3 =>
            {
                std::thread::sleep(Duration::from_millis(15 * (attempt as u64 + 1)));
            }
            Err(e) => return Err(E::from(e)),
        }
    }
    unreachable!("retry loop returns on attempt == 3")
}

/// Opens an existing SQLite database in strict read-only mode (no file creation, no WAL/write lock).
pub fn open_db_readonly(path: &Path, busy_timeout_ms: u64) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    Ok(conn)
}

/// Runs schema migrations up to `SCHEMA_VERSION` only when needed,
/// reading `user_version` outside any transaction to avoid write-lock contention.
pub fn init_db(conn: &mut Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    with_immediate_tx(conn, |tx| {
        let tx_version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if tx_version < 1 {
            tx.execute_batch(SCHEMA_V1_SQL)?;
        }
        if tx_version < 2 {
            tx.execute_batch(SCHEMA_V2_SQL)?;
        }
        Ok::<(), rusqlite::Error>(())
    })
}

/// Backward-compatible alias for M0 spike tests.
pub fn init_spike_schema(conn: &mut Connection) -> rusqlite::Result<()> {
    init_db(conn)
}

/// Allocates the next monotonic `seq` inside an already-open `BEGIN IMMEDIATE` transaction.
pub fn allocate_seq_in_tx(tx: &Transaction<'_>) -> rusqlite::Result<i64> {
    tx.query_row(
        "UPDATE meta_seq SET next_seq = next_seq + 1 WHERE id = 1 RETURNING next_seq - 1",
        [],
        |row| row.get(0),
    )
}

/// Allocates the next monotonic sequence number inside a `BEGIN IMMEDIATE` transaction.
pub fn allocate_seq_immediate(conn: &mut Connection) -> rusqlite::Result<i64> {
    with_immediate_tx(conn, allocate_seq_in_tx)
}

/// Registers (or updates branch for) a workspace and returns its `id`.
pub fn register_workspace(
    conn: &mut Connection,
    root_path: &str,
    branch: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<i64> {
    with_immediate_tx(conn, |tx| {
        tx.execute(
            "INSERT INTO workspaces (root_path, current_branch, paused, created_at)
             VALUES (?1, ?2, 0, ?3)
             ON CONFLICT(root_path) DO UPDATE SET
                current_branch = COALESCE(excluded.current_branch, workspaces.current_branch)",
            params![root_path, branch, now_ms],
        )?;
        tx.query_row(
            "SELECT id FROM workspaces WHERE root_path = ?1",
            params![root_path],
            |row| row.get(0),
        )
    })
}

/// Records a file revision inside an already-open `BEGIN IMMEDIATE` transaction.
pub fn record_file_revision_in_tx(
    tx: &Transaction<'_>,
    rev: &NewFileRevision<'_>,
) -> rusqlite::Result<RecordedRevision> {
    let norm_path = normalize_rel_path(rev.rel_path);
    let seq = allocate_seq_in_tx(tx)?;
    let new_id = insert_revision_row(tx, rev, &norm_path, seq)?;

    let reverted_ids = if let Some(new_hash) = rev.new_blob_hash {
        mark_reverted_chain(tx, rev, &norm_path, new_id, new_hash)?
    } else {
        Vec::new()
    };

    tx.execute(
        "INSERT INTO memory_fts (workspace_id, entity_type, entity_id, content)
         VALUES (?1, 'file_rev', ?2, ?3)",
        params![rev.workspace_id, new_id, &norm_path],
    )?;

    Ok(RecordedRevision {
        id: new_id,
        seq,
        reverted_ids,
    })
}

/// Records a file revision with normalized `rel_path`, detects `REVERTED`, and indexes in `memory_fts`.
pub fn record_file_revision(
    conn: &mut Connection,
    rev: &NewFileRevision<'_>,
) -> rusqlite::Result<RecordedRevision> {
    with_immediate_tx(conn, |tx| record_file_revision_in_tx(tx, rev))
}

fn insert_revision_row(
    tx: &Transaction<'_>,
    rev: &NewFileRevision<'_>,
    norm_path: &str,
    seq: i64,
) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO file_revisions (
            workspace_id, session_id, seq, source, agent_session_id, rel_path,
            prev_blob_hash, new_blob_hash, lines_added, lines_removed,
            event_kind, reverted_by_rev_id, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12)",
        params![
            rev.workspace_id,
            rev.session_id,
            seq,
            rev.source,
            rev.agent_session_id,
            norm_path,
            rev.prev_blob_hash,
            rev.new_blob_hash,
            rev.lines_added,
            rev.lines_removed,
            rev.event_kind,
            rev.created_at,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn mark_reverted_chain(
    tx: &Transaction<'_>,
    rev: &NewFileRevision<'_>,
    norm_path: &str,
    new_id: i64,
    new_hash: &str,
) -> rusqlite::Result<Vec<i64>> {
    let Some((match_id, match_prev, match_new)) = find_revert_anchor(
        tx,
        rev.workspace_id,
        rev.session_id,
        norm_path,
        new_id,
        new_hash,
    )?
    else {
        return Ok(Vec::new());
    };

    let start_inclusive =
        match_new.as_deref() != Some(new_hash) && match_prev.as_deref() == Some(new_hash);
    let sql = if start_inclusive {
        "SELECT id FROM file_revisions
         WHERE workspace_id = ?1 AND rel_path = ?2 AND (?3 IS NULL OR session_id = ?3)
           AND id >= ?4 AND id < ?5 AND reverted_by_rev_id IS NULL
         ORDER BY id ASC"
    } else {
        "SELECT id FROM file_revisions
         WHERE workspace_id = ?1 AND rel_path = ?2 AND (?3 IS NULL OR session_id = ?3)
           AND id > ?4 AND id < ?5 AND reverted_by_rev_id IS NULL
         ORDER BY id ASC"
    };

    let ids: Vec<i64> = {
        let mut stmt = tx.prepare(sql)?;
        let rows = stmt
            .query_map(
                params![rev.workspace_id, norm_path, rev.session_id, match_id, new_id],
                |r| r.get(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    for &rid in &ids {
        tx.execute(
            "UPDATE file_revisions SET reverted_by_rev_id = ?1 WHERE id = ?2",
            params![new_id, rid],
        )?;
        tx.execute(
            "INSERT INTO causal_links (
                workspace_id, source_type, source_id,
                target_type, target_id, relation, confidence, created_at
             ) VALUES (?1, 'file_rev', ?2, 'file_rev', ?3, 'REVERTED', 1.0, ?4)",
            params![rev.workspace_id, rid, new_id, rev.created_at],
        )?;
    }

    Ok(ids)
}

type RevertAnchor = (i64, Option<String>, Option<String>);

fn find_revert_anchor(
    tx: &Transaction<'_>,
    workspace_id: i64,
    session_id: Option<i64>,
    norm_path: &str,
    before_id: i64,
    target_hash: &str,
) -> rusqlite::Result<Option<RevertAnchor>> {
    tx.query_row(
        "SELECT id, prev_blob_hash, new_blob_hash
         FROM file_revisions
         WHERE workspace_id = ?1 AND rel_path = ?2
           AND (?3 IS NULL OR session_id = ?3)
           AND id < ?4 AND reverted_by_rev_id IS NULL
           AND (new_blob_hash = ?5 OR prev_blob_hash = ?5)
         ORDER BY id DESC
         LIMIT 1",
        params![workspace_id, norm_path, session_id, before_id, target_hash],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
}

pub(crate) fn is_no_such_table_err(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(_, Some(msg))
            if msg.to_ascii_lowercase().contains("no such table")
    )
}

/// Searches `memory_fts` up to `limit` rows using quoted FTS5 trigram matching for >= 3 chars,
/// falling back to escaped `LIKE` for shorter keywords. Orders newest-first by `rowid DESC`.
pub fn search_memory(
    conn: &Connection,
    workspace_id: i64,
    keyword: &str,
    limit: usize,
) -> rusqlite::Result<Vec<(String, i64, String)>> {
    let trimmed = keyword.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let safe_limit = limit.clamp(1, 500) as i64;

    if trimmed.chars().count() < 3 {
        let escaped_like = trimmed
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped_like}%");
        let mut stmt = conn.prepare(
            "SELECT entity_type, entity_id, content
             FROM memory_fts
             WHERE workspace_id = ?1 AND content LIKE ?2 ESCAPE '\\'
             ORDER BY rowid DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![workspace_id, pattern, safe_limit], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        return rows.collect();
    }

    let quoted = format!("\"{}\"", trimmed.replace('"', "\"\""));
    let mut stmt = conn.prepare(
        "SELECT entity_type, entity_id, content
         FROM memory_fts
         WHERE workspace_id = ?1 AND memory_fts MATCH ?2
         ORDER BY rowid DESC
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(params![workspace_id, quoted, safe_limit], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    rows.collect()
}

/// Searches `memory_fts` with `entity_type` and `created_at >= since_ms` filters pushed down into SQL
/// BEFORE `LIMIT`, ordered newest-first by entity timestamp (`created_at DESC, rowid DESC`).
pub fn search_memory_filtered(
    conn: &Connection,
    workspace_id: i64,
    keyword: &str,
    entity_type: Option<&str>,
    since_ms: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<(String, i64, String)>> {
    let trimmed = keyword.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let safe_limit = limit.clamp(1, 500) as i64;

    if trimmed.chars().count() < 3 {
        let escaped_like = trimmed
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped_like}%");
        let mut stmt = conn.prepare(
            "SELECT memory_fts.entity_type, memory_fts.entity_id, memory_fts.content
             FROM memory_fts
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
               AND memory_fts.content LIKE ?2 ESCAPE '\\'
               AND (?3 IS NULL OR memory_fts.entity_type = ?3)
               AND (?4 IS NULL OR COALESCE(r.created_at, c.created_at, h.created_at) >= ?4)
             ORDER BY COALESCE(r.created_at, c.created_at, h.created_at) DESC, memory_fts.rowid DESC
             LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            params![workspace_id, pattern, entity_type, since_ms, safe_limit],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        return rows.collect();
    }

    let quoted = format!("\"{}\"", trimmed.replace('"', "\"\""));
    let mut stmt = conn.prepare(
        "SELECT memory_fts.entity_type, memory_fts.entity_id, memory_fts.content
         FROM memory_fts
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
           AND (?4 IS NULL OR COALESCE(r.created_at, c.created_at, h.created_at) >= ?4)
         ORDER BY COALESCE(r.created_at, c.created_at, h.created_at) DESC, memory_fts.rowid DESC
         LIMIT ?5",
    )?;
    let rows = stmt.query_map(
        params![workspace_id, quoted, entity_type, since_ms, safe_limit],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    rows.collect()
}

/// Removes an indexed entity from `memory_fts` and `memory_embeddings` atomically, optimizes FTS5,
/// and attempts `wal_checkpoint(TRUNCATE)`.
/// Returns `true` if WAL truncation completed without active reader contention (`busy == 0`).
pub fn forget_memory_entity(
    conn: &Connection,
    workspace_id: i64,
    entity_type: &str,
    entity_id: i64,
) -> rusqlite::Result<bool> {
    conn.execute_batch("SAVEPOINT cw_forget_entity;")?;
    let res = (|| -> rusqlite::Result<()> {
        conn.execute(
            "DELETE FROM memory_fts
             WHERE workspace_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
            params![workspace_id, entity_type, entity_id],
        )?;
        match conn.execute(
            "DELETE FROM memory_embeddings
             WHERE workspace_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
            params![workspace_id, entity_type, entity_id],
        ) {
            Ok(_) => {}
            Err(e) if is_no_such_table_err(&e) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    })();
    match res {
        Ok(()) => conn.execute_batch("RELEASE SAVEPOINT cw_forget_entity;")?,
        Err(e) => {
            let _ = conn.execute_batch(
                "ROLLBACK TO SAVEPOINT cw_forget_entity; RELEASE SAVEPOINT cw_forget_entity;",
            );
            return Err(e);
        }
    }
    conn.execute_batch("INSERT INTO memory_fts(memory_fts) VALUES('optimize');")?;
    checkpoint_truncate_with_retry(conn)
}

/// Deletes all revisions and links for `rel_path`, deletes orphaned CAS blobs inside the
/// `BEGIN IMMEDIATE` write lock (preventing reuse races), and reports WAL checkpoint completion.
pub fn forget_by_path(
    conn: &mut Connection,
    cas: Option<&CasStore>,
    workspace_id: i64,
    rel_path: &str,
) -> Result<ForgetReport, ForgetError> {
    let norm_path = normalize_rel_path(rel_path);
    let (unreferenced_hashes, deleted_blobs) = with_immediate_tx(conn, |tx| {
        let (rev_ids, candidates) = collect_revisions_and_hashes(
            tx,
            "SELECT id, prev_blob_hash, new_blob_hash FROM file_revisions
             WHERE workspace_id = ?1 AND rel_path = ?2",
            params![workspace_id, &norm_path],
        )?;
        delete_fts_entities(tx, workspace_id, "file_rev", &rev_ids)?;
        tx.execute(
            "UPDATE file_revisions SET reverted_by_rev_id = NULL
             WHERE workspace_id = ?1 AND reverted_by_rev_id IN (
                 SELECT id FROM file_revisions WHERE workspace_id = ?1 AND rel_path = ?2
             )",
            params![workspace_id, &norm_path],
        )?;
        tx.execute(
            "DELETE FROM file_revisions WHERE workspace_id = ?1 AND rel_path = ?2",
            params![workspace_id, &norm_path],
        )?;
        cleanup_orphaned_links(tx, workspace_id)?;
        let orphans = collect_unreferenced_hashes(tx, candidates)?;
        let deleted = purge_cas_inside_tx(cas, &orphans)?;
        Ok::<_, ForgetError>((orphans, deleted))
    })?;

    finalize_forget(conn, unreferenced_hashes, deleted_blobs)
}

/// Deletes workspace activity at or after `cutoff_ms`, purges orphaned CAS blobs inside the
/// `BEGIN IMMEDIATE` write lock, and reports WAL checkpoint completion.
pub fn forget_since(
    conn: &mut Connection,
    cas: Option<&CasStore>,
    workspace_id: i64,
    cutoff_ms: i64,
) -> Result<ForgetReport, ForgetError> {
    let (unreferenced_hashes, deleted_blobs) = with_immediate_tx(conn, |tx| {
        let (rev_ids, candidates) = collect_revisions_and_hashes(
            tx,
            "SELECT id, prev_blob_hash, new_blob_hash FROM file_revisions
             WHERE workspace_id = ?1 AND created_at >= ?2",
            params![workspace_id, cutoff_ms],
        )?;
        delete_fts_entities(tx, workspace_id, "file_rev", &rev_ids)?;
        delete_entities_since(tx, workspace_id, cutoff_ms)?;
        cleanup_orphaned_links(tx, workspace_id)?;
        let orphans = collect_unreferenced_hashes(tx, candidates)?;
        let deleted = purge_cas_inside_tx(cas, &orphans)?;
        Ok::<_, ForgetError>((orphans, deleted))
    })?;

    finalize_forget(conn, unreferenced_hashes, deleted_blobs)
}

fn delete_entities_since(
    tx: &Transaction<'_>,
    workspace_id: i64,
    cutoff_ms: i64,
) -> rusqlite::Result<()> {
    let cmd_ids = query_ids(
        tx,
        "SELECT id FROM command_runs WHERE workspace_id = ?1 AND created_at >= ?2",
        params![workspace_id, cutoff_ms],
    )?;
    delete_fts_entities(tx, workspace_id, "cmd", &cmd_ids)?;

    let handoff_ids = query_ids(
        tx,
        "SELECT id FROM handoffs WHERE workspace_id = ?1 AND created_at >= ?2",
        params![workspace_id, cutoff_ms],
    )?;
    delete_fts_entities(tx, workspace_id, "handoff", &handoff_ids)?;

    tx.execute(
        "UPDATE file_revisions SET reverted_by_rev_id = NULL
         WHERE workspace_id = ?1 AND reverted_by_rev_id IN (
             SELECT id FROM file_revisions WHERE workspace_id = ?1 AND created_at >= ?2
         )",
        params![workspace_id, cutoff_ms],
    )?;
    tx.execute(
        "DELETE FROM file_revisions WHERE workspace_id = ?1 AND created_at >= ?2",
        params![workspace_id, cutoff_ms],
    )?;
    tx.execute(
        "DELETE FROM command_runs WHERE workspace_id = ?1 AND created_at >= ?2",
        params![workspace_id, cutoff_ms],
    )?;
    tx.execute(
        "DELETE FROM handoffs WHERE workspace_id = ?1 AND created_at >= ?2",
        params![workspace_id, cutoff_ms],
    )?;
    tx.execute(
        "DELETE FROM checkpoints WHERE workspace_id = ?1 AND created_at >= ?2",
        params![workspace_id, cutoff_ms],
    )?;
    tx.execute(
        "DELETE FROM work_sessions WHERE workspace_id = ?1 AND started_at >= ?2",
        params![workspace_id, cutoff_ms],
    )?;
    Ok(())
}

fn finalize_forget(
    conn: &Connection,
    unreferenced_hashes: Vec<String>,
    deleted_blobs: usize,
) -> Result<ForgetReport, ForgetError> {
    conn.execute_batch("INSERT INTO memory_fts(memory_fts) VALUES('optimize');")?;
    let checkpoint_completed = checkpoint_truncate_with_retry(conn)?;
    Ok(ForgetReport {
        unreferenced_hashes,
        deleted_blobs,
        checkpoint_completed,
        wal_busy: !checkpoint_completed,
    })
}

pub fn checkpoint_truncate_with_retry(conn: &Connection) -> rusqlite::Result<bool> {
    for attempt in 0..5 {
        let busy: i64 =
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        if busy == 0 {
            return Ok(true);
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    Ok(false)
}

pub(crate) fn purge_cas_inside_tx(cas: Option<&CasStore>, orphans: &[String]) -> io::Result<usize> {
    let Some(store) = cas else {
        return Ok(0);
    };
    let mut deleted = 0usize;
    for hash in orphans {
        if store.delete_blob(hash)? {
            deleted += 1;
        }
    }
    Ok(deleted)
}

fn collect_revisions_and_hashes<P: rusqlite::Params>(
    tx: &Transaction<'_>,
    sql: &str,
    params: P,
) -> rusqlite::Result<(Vec<i64>, HashSet<String>)> {
    let mut stmt = tx.prepare(sql)?;
    let mut rows = stmt.query(params)?;
    let mut ids = Vec::new();
    let mut candidates = HashSet::new();
    while let Some(row) = rows.next()? {
        ids.push(row.get::<_, i64>(0)?);
        if let Some(h) = row.get::<_, Option<String>>(1)? {
            candidates.insert(h);
        }
        if let Some(h) = row.get::<_, Option<String>>(2)? {
            candidates.insert(h);
        }
    }
    Ok((ids, candidates))
}

fn query_ids<P: rusqlite::Params>(
    tx: &Transaction<'_>,
    sql: &str,
    params: P,
) -> rusqlite::Result<Vec<i64>> {
    let mut stmt = tx.prepare(sql)?;
    let ids = stmt
        .query_map(params, |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

pub(crate) fn delete_fts_entities(
    tx: &Transaction<'_>,
    workspace_id: i64,
    entity_type: &str,
    ids: &[i64],
) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare(
        "DELETE FROM memory_fts
         WHERE workspace_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
    )?;
    let mut emb_stmt = match tx.prepare(
        "DELETE FROM memory_embeddings
         WHERE workspace_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
    ) {
        Ok(s) => Some(s),
        Err(e) if is_no_such_table_err(&e) => None,
        Err(e) => return Err(e),
    };
    for &id in ids {
        stmt.execute(params![workspace_id, entity_type, id])?;
        if let Some(ref mut es) = emb_stmt {
            es.execute(params![workspace_id, entity_type, id])?;
        }
    }
    Ok(())
}

/// Sweeps any orphaned rows in `memory_embeddings` whose source entity no longer exists in `memory_fts`
/// (e.g., after an older v0.4 daemon/GC or race with concurrent `cw index`).
pub(crate) fn cleanup_orphaned_embeddings(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
    match tx.execute(
        "DELETE FROM memory_embeddings
         WHERE NOT EXISTS (
           SELECT 1 FROM memory_fts f
           WHERE f.workspace_id = memory_embeddings.workspace_id
             AND f.entity_type = memory_embeddings.entity_type
             AND f.entity_id = memory_embeddings.entity_id
         )",
        [],
    ) {
        Ok(n) => Ok(n),
        Err(e) if is_no_such_table_err(&e) => Ok(0),
        Err(e) => Err(e),
    }
}

pub(crate) fn cleanup_orphaned_links(tx: &Transaction<'_>, workspace_id: i64) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM causal_links
         WHERE workspace_id = ?1
           AND (
             (source_type = 'file_rev' AND source_id NOT IN (SELECT id FROM file_revisions WHERE workspace_id = ?1))
             OR (target_type = 'file_rev' AND target_id NOT IN (SELECT id FROM file_revisions WHERE workspace_id = ?1))
             OR (source_type = 'cmd' AND source_id NOT IN (SELECT id FROM command_runs WHERE workspace_id = ?1))
             OR (target_type = 'cmd' AND target_id NOT IN (SELECT id FROM command_runs WHERE workspace_id = ?1))
           )",
        params![workspace_id],
    )?;
    Ok(())
}

pub(crate) fn collect_unreferenced_hashes(
    tx: &Transaction<'_>,
    candidates: HashSet<String>,
) -> rusqlite::Result<Vec<String>> {
    let mut unreferenced = Vec::new();
    for hash in candidates {
        let still_used: i64 = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM file_revisions
                WHERE prev_blob_hash = ?1 OR new_blob_hash = ?1
            )",
            params![&hash],
            |row| row.get(0),
        )?;
        if still_used == 0 {
            unreferenced.push(hash);
        }
    }
    Ok(unreferenced)
}
