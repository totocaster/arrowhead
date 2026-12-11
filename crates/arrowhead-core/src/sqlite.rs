//! SQLite persistence layer for Arrowhead.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Once,
        atomic::{AtomicI32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
    types::Value as SqlValue,
};
use serde_json::Value;
use tracing::{debug, info};

use crate::{
    MetadataMap, NoteRecord,
    embeddings::EMBEDDING_TABLE_NAME,
    graph::{LinkReason, LinkResolutionRecord, LinkTargets, normalise_link_lookup},
    metadata::{MetadataExtraction, WikiLink},
    metrics::{
        MetricIssueCode, MetricIssueSeverity, MetricRecord, MetricValidationIssue,
        MetricValidationStatus, ParsedMetricRow, metrics_rows_fingerprint,
    },
    metrics_service::{MetricFileSummary, MetricRecordEntry, MetricsQuery},
    query::{QueryFilters, parse_absolute_date},
};

thread_local! {
    static THREAD_CONNECTIONS: RefCell<HashMap<usize, Vec<PooledConnection<SqliteConnectionManager>>>> =
        RefCell::new(HashMap::new());
}

static NEXT_DATABASE_ID: AtomicUsize = AtomicUsize::new(1);
static SQLITE_VEC_REGISTER: Once = Once::new();
static SQLITE_VEC_STATUS: AtomicI32 = AtomicI32::new(rusqlite::ffi::SQLITE_OK);

/// Current schema version for the Arrowhead index database.
const INDEX_SCHEMA_VERSION: i32 = 8;

/// How long a connection waits for another connection's lock before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Tracks existing index metadata for a note to drive staleness checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteIndexState {
    /// Filesystem modification timestamp stored in the index.
    pub file_modified_at: DateTime<Utc>,
    /// When the note was last indexed.
    pub indexed_at: DateTime<Utc>,
    /// [`NoteRecord::content_fingerprint`] of the indexed content.
    pub content_fingerprint: String,
}

/// How a user-supplied note reference resolved to an indexed note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteReferenceMatchKind {
    /// Exact note id match.
    ExactId,
    /// Case-insensitive note id match.
    NormalizedId,
    /// Case-insensitive note title match.
    Title,
    /// Case-insensitive note alias match.
    Alias,
}

/// Canonical result for a resolved note reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedNoteReference {
    /// Canonical note identifier stored in the index.
    pub note_id: String,
    /// Match strategy used to resolve the reference.
    pub kind: NoteReferenceMatchKind,
}

/// Indexed note row with timestamps useful for exploratory context queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedNoteRecord {
    /// Stable note identifier.
    pub id: String,
    /// Optional note title.
    pub title: Option<String>,
    /// Vault-relative note path.
    pub relative_path: String,
    /// Filesystem modification timestamp stored in the index.
    pub file_modified_at: DateTime<Utc>,
    /// When the note was last indexed.
    pub indexed_at: DateTime<Utc>,
    /// Filesystem creation timestamp when known.
    pub created_at: Option<DateTime<Utc>>,
}

/// Tracks existing index metadata for a metrics file to drive staleness checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricFileState {
    /// Filesystem modification timestamp stored in the index.
    pub file_modified_at: DateTime<Utc>,
    /// When the metrics file was last indexed.
    pub indexed_at: DateTime<Utc>,
    /// [`metrics_rows_fingerprint`] of the indexed rows.
    pub content_fingerprint: String,
}

/// Wrapper around a connection pool for the SQLite index database.
#[derive(Debug, Clone)]
pub struct IndexDatabase {
    pool: Pool<SqliteConnectionManager>,
    id: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SchemaAccess {
    Indexer,
    Client,
}

impl IndexDatabase {
    /// Open the database at the supplied path, creating its schema, or
    /// rebuilding it in place when an older release wrote it.
    ///
    /// Fails without changes when a newer release wrote the database.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_access(path.as_ref(), SchemaAccess::Indexer)
    }

    /// Open a CLI or MCP index without allowing a rebuild that discards embeddings.
    pub fn open_for_client(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_access(path.as_ref(), SchemaAccess::Client)
    }

    fn open_with_access(path: &Path, access: SchemaAccess) -> Result<Self> {
        let path = path.to_path_buf();
        debug!(path = %path.display(), "initialising SQLite index database");

        ensure_sqlite_vec_registered()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create database directory {}", parent.display())
            })?;
        }

        initialise_schema(&path, access)
            .with_context(|| format!("failed to initialise index database {}", path.display()))?;

        // Pragmas are per-connection in SQLite, so every pooled connection must
        // run them: without `foreign_keys` the ON DELETE CASCADE clauses are
        // silently ignored, and without `busy_timeout` concurrent access fails
        // immediately with SQLITE_BUSY.
        let manager = SqliteConnectionManager::file(&path).with_init(init_connection);
        let pool = Pool::builder()
            .max_size(32)
            .connection_timeout(Duration::from_secs(120))
            .build(manager)
            .context("failed to build SQLite connection pool")?;

        let id = NEXT_DATABASE_ID.fetch_add(1, Ordering::SeqCst);
        debug!(
            path = %path.display(),
            database_id = id,
            "SQLite index database ready"
        );

        Ok(Self { pool, id })
    }

    /// Borrow a pooled SQLite connection.
    pub fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>> {
        self.pool
            .get()
            .context("failed to acquire SQLite connection from pool")
    }

    /// Borrow a connection scoped to the current thread, reusing it across calls.
    pub fn connection_for_thread(&self) -> Result<ThreadConnection> {
        if let Some(conn) = THREAD_CONNECTIONS.with(|cell| {
            let mut map = cell.borrow_mut();
            map.get_mut(&self.id).and_then(|stack| stack.pop())
        }) {
            return Ok(ThreadConnection {
                id: self.id,
                conn: Some(conn),
            });
        }

        let conn = self.connection()?;
        Ok(ThreadConnection {
            id: self.id,
            conn: Some(conn),
        })
    }

    /// Retrieve existing indexing state for a note.
    pub fn note_state(&self, note_id: &str) -> Result<Option<NoteIndexState>> {
        let conn = self.connection()?;
        let row = conn
            .query_row(
                "SELECT file_modified_at, indexed_at, content_fingerprint FROM notes WHERE id = ?1",
                [note_id],
                |row| {
                    let file_modified: i64 = row.get(0)?;
                    let indexed: i64 = row.get(1)?;
                    let fingerprint: String = row.get(2)?;
                    Ok((file_modified, indexed, fingerprint))
                },
            )
            .optional()
            .context("failed to query note indexing state")?;

        row.map(
            |(file_modified, indexed, content_fingerprint)| -> Result<_> {
                Ok(NoteIndexState {
                    file_modified_at: from_micros(file_modified)?,
                    indexed_at: from_micros(indexed)?,
                    content_fingerprint,
                })
            },
        )
        .transpose()
    }

    /// Retrieve indexing state for every note as a single lookup table.
    pub fn note_states(&self) -> Result<HashMap<String, NoteIndexState>> {
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare("SELECT id, file_modified_at, indexed_at, content_fingerprint FROM notes")?;
        let mut rows = stmt.query([])?;
        let mut result = HashMap::new();

        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let file_modified: i64 = row.get(1)?;
            let indexed: i64 = row.get(2)?;
            result.insert(
                id,
                NoteIndexState {
                    file_modified_at: from_micros(file_modified)?,
                    indexed_at: from_micros(indexed)?,
                    content_fingerprint: row.get(3)?,
                },
            );
        }

        Ok(result)
    }

    /// List indexed notes whose creation timestamp falls inside the supplied inclusive range.
    pub fn notes_created_between(
        &self,
        start_micros: i64,
        end_micros: i64,
    ) -> Result<Vec<IndexedNoteRecord>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, title, relative_path, file_modified_at, indexed_at, created_at
             FROM notes
             WHERE created_at IS NOT NULL
               AND created_at >= ?1
               AND created_at <= ?2
             ORDER BY created_at DESC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![start_micros, end_micros], |row| {
                let file_modified_at: i64 = row.get(3)?;
                let indexed_at: i64 = row.get(4)?;
                let created_at: Option<i64> = row.get(5)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    file_modified_at,
                    indexed_at,
                    created_at,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        rows.into_iter()
            .map(
                |(id, title, relative_path, file_modified_at, indexed_at, created_at)| -> Result<_> {
                    Ok(IndexedNoteRecord {
                        id,
                        title,
                        relative_path,
                        file_modified_at: from_micros(file_modified_at)?,
                        indexed_at: from_micros(indexed_at)?,
                        created_at: created_at.map(from_micros).transpose()?,
                    })
                },
            )
            .collect()
    }

    /// List indexed notes whose modification timestamp falls inside the supplied inclusive range.
    pub fn notes_modified_between(
        &self,
        start_micros: i64,
        end_micros: i64,
    ) -> Result<Vec<IndexedNoteRecord>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, title, relative_path, file_modified_at, indexed_at, created_at
             FROM notes
             WHERE file_modified_at >= ?1
               AND file_modified_at <= ?2
             ORDER BY file_modified_at DESC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![start_micros, end_micros], |row| {
                let file_modified_at: i64 = row.get(3)?;
                let indexed_at: i64 = row.get(4)?;
                let created_at: Option<i64> = row.get(5)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    file_modified_at,
                    indexed_at,
                    created_at,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        rows.into_iter()
            .map(
                |(id, title, relative_path, file_modified_at, indexed_at, created_at)| -> Result<_> {
                    Ok(IndexedNoteRecord {
                        id,
                        title,
                        relative_path,
                        file_modified_at: from_micros(file_modified_at)?,
                        indexed_at: from_micros(indexed_at)?,
                        created_at: created_at.map(from_micros).transpose()?,
                    })
                },
            )
            .collect()
    }

    /// Retrieve existing indexing state for a metrics file.
    pub fn metric_file_state(&self, relative_path: &str) -> Result<Option<MetricFileState>> {
        let conn = self.connection()?;
        let row = conn
            .query_row(
                "SELECT file_modified_at, indexed_at, content_fingerprint
                 FROM metric_files WHERE relative_path = ?1",
                [relative_path],
                |row| {
                    let file_modified: i64 = row.get(0)?;
                    let indexed: i64 = row.get(1)?;
                    let fingerprint: String = row.get(2)?;
                    Ok((file_modified, indexed, fingerprint))
                },
            )
            .optional()
            .context("failed to query metrics file indexing state")?;

        row.map(
            |(file_modified, indexed, content_fingerprint)| -> Result<_> {
                Ok(MetricFileState {
                    file_modified_at: from_micros(file_modified)?,
                    indexed_at: from_micros(indexed)?,
                    content_fingerprint,
                })
            },
        )
        .transpose()
    }

    /// Retrieve indexing state for every metrics file as a single lookup table.
    pub fn metric_file_states(&self) -> Result<HashMap<String, MetricFileState>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT relative_path, file_modified_at, indexed_at, content_fingerprint FROM metric_files",
        )?;
        let mut rows = stmt.query([])?;
        let mut result = HashMap::new();

        while let Some(row) = rows.next()? {
            let relative_path: String = row.get(0)?;
            let file_modified: i64 = row.get(1)?;
            let indexed: i64 = row.get(2)?;
            result.insert(
                relative_path,
                MetricFileState {
                    file_modified_at: from_micros(file_modified)?,
                    indexed_at: from_micros(indexed)?,
                    content_fingerprint: row.get(3)?,
                },
            );
        }

        Ok(result)
    }

    /// List indexed metrics files with stored validation counts.
    pub fn list_metric_files(&self) -> Result<Vec<MetricFileSummary>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT relative_path, file_modified_at, indexed_at, row_count, record_count, warning_count, error_count
             FROM metric_files
             ORDER BY relative_path ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut files = Vec::new();

        while let Some(row) = rows.next()? {
            let relative_path: String = row.get(0)?;
            let file_modified_at: i64 = row.get(1)?;
            let indexed_at: i64 = row.get(2)?;
            let row_count: i64 = row.get(3)?;
            let record_count: i64 = row.get(4)?;
            let warning_count: i64 = row.get(5)?;
            let error_count: i64 = row.get(6)?;
            files.push(MetricFileSummary {
                relative_path: relative_path.into(),
                file_modified_at: from_micros(file_modified_at)?,
                indexed_at: from_micros(indexed_at)?,
                row_count: row_count.max(0) as u64,
                record_count: record_count.max(0) as u64,
                warning_count: warning_count.max(0) as u64,
                error_count: error_count.max(0) as u64,
            });
        }

        Ok(files)
    }

    /// Load a single indexed metric record by stable id.
    pub fn metric_record_by_id(&self, id: &str) -> Result<Option<MetricRecordEntry>> {
        let conn = self.connection()?;
        let row = conn
            .query_row(
                "SELECT source_file, source_line FROM metric_records WHERE id = ?1",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .context("failed to query metric record")?;

        row.map(|(source_file, source_line)| {
            load_metric_record_entry(&conn, &source_file, source_line as usize)
        })
        .transpose()
    }

    /// Search indexed metric records using the supplied structured query.
    pub fn search_metric_records(
        &self,
        query: &MetricsQuery,
        limit: Option<usize>,
    ) -> Result<Vec<MetricRecordEntry>> {
        let conn = self.connection()?;
        let mut sql = String::from(
            "SELECT source_file, source_line
             FROM metric_records
             WHERE 1 = 1",
        );
        let mut params: Vec<SqlValue> = Vec::new();

        for key in &query.key_filters {
            sql.push_str(" AND LOWER(key) = ?");
            params.push(SqlValue::from(key.to_ascii_lowercase()));
        }

        for source in &query.source_filters {
            sql.push_str(" AND LOWER(source) = ?");
            params.push(SqlValue::from(source.to_ascii_lowercase()));
        }

        for file in &query.file_filters {
            sql.push_str(" AND LOWER(source_file) LIKE ?");
            params.push(SqlValue::from(like_pattern(file)));
        }

        for note in &query.note_filters {
            sql.push_str(" AND LOWER(COALESCE(note, '')) LIKE ?");
            params.push(SqlValue::from(like_pattern(note)));
        }

        if let Some(range) = &query.date_range {
            if let Some(start) = range.lower_bound_micros() {
                sql.push_str(" AND COALESCE(date_micros, ts_utc) >= ?");
                params.push(SqlValue::from(start));
            }
            if let Some(end) = range.upper_bound_micros() {
                sql.push_str(" AND COALESCE(date_micros, ts_utc) <= ?");
                params.push(SqlValue::from(end));
            }
        }

        for term in &query.text_terms {
            sql.push_str(
                " AND (
                    LOWER(COALESCE(note, '')) LIKE ?
                    OR LOWER(raw_line) LIKE ?
                    OR LOWER(source_file) LIKE ?
                    OR LOWER(COALESCE(tags_json, '')) LIKE ?
                    OR LOWER(COALESCE(context_json, '')) LIKE ?
                    OR LOWER(COALESCE(extra_fields_json, '')) LIKE ?
                )",
            );
            let pattern = like_pattern(term);
            for _ in 0..6 {
                params.push(SqlValue::from(pattern.clone()));
            }
        }

        sql.push_str(
            " ORDER BY COALESCE(date_micros, ts_utc) DESC, source_file ASC, source_line ASC",
        );
        if let Some(limit) = limit {
            sql.push_str(" LIMIT ?");
            params.push(SqlValue::from(limit.max(1) as i64));
        }

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;

        let mut records = Vec::new();
        for row in rows {
            let (source_file, source_line) = row?;
            records.push(load_metric_record_entry(
                &conn,
                &source_file,
                source_line as usize,
            )?);
        }

        Ok(records)
    }

    /// List every note identifier stored in the index.
    pub fn list_note_ids(&self) -> Result<Vec<String>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare("SELECT id FROM notes ORDER BY id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;

        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }

        Ok(ids)
    }

    /// Indexed notes whose files lie at or below any of `scopes`, as note id
    /// and vault-relative path. The empty scope is the whole vault.
    pub fn notes_within(&self, scopes: &[PathBuf]) -> Result<Vec<(String, PathBuf)>> {
        let conn = self.connection()?;
        let mut all = conn.prepare_cached("SELECT id, relative_path FROM notes")?;
        let mut range = conn.prepare_cached(
            "SELECT id, relative_path FROM notes WHERE relative_path >= ?1 AND relative_path < ?2",
        )?;
        let mut found = Vec::new();
        for scope in scopes {
            let prefix = scope.to_string_lossy();
            // '0' follows '/', so the range holds the scope and everything inside
            // it, plus names that merely start with it, which the filter drops.
            let mut rows = if prefix.is_empty() {
                all.query([])?
            } else {
                range.query(params![prefix, format!("{prefix}0")])?
            };
            while let Some(row) = rows.next()? {
                let path = PathBuf::from(row.get::<_, String>(1)?);
                if path.starts_with(scope) {
                    found.push((row.get(0)?, path));
                }
            }
        }
        Ok(found)
    }

    /// Return the number of notes currently stored in the index.
    pub fn note_count(&self) -> Result<u64> {
        let conn = self.connection()?;
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM notes", [], |row| row.get(0))
            .context("failed to count notes")?;
        Ok(count.max(0) as u64)
    }

    /// Resolve a note reference using exact ids plus case-insensitive id, title, and alias
    /// matching. Ambiguous title or alias matches return an error instead of guessing.
    pub fn resolve_note_reference(&self, candidate: &str) -> Result<Option<ResolvedNoteReference>> {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        if self.note_state(trimmed)?.is_some() {
            return Ok(Some(ResolvedNoteReference {
                note_id: trimmed.to_string(),
                kind: NoteReferenceMatchKind::ExactId,
            }));
        }

        let conn = self.connection()?;
        let normalized = normalise_link_lookup(trimmed);

        if let Some(note_id) = resolve_unique_note_match(
            trimmed,
            "note ids",
            collect_note_ids_matching(&conn, &normalized)?,
        )? {
            return Ok(Some(ResolvedNoteReference {
                note_id,
                kind: NoteReferenceMatchKind::NormalizedId,
            }));
        }

        if let Some(note_id) = resolve_unique_note_match(
            trimmed,
            "note titles",
            collect_note_titles_matching(&conn, &normalized)?,
        )? {
            return Ok(Some(ResolvedNoteReference {
                note_id,
                kind: NoteReferenceMatchKind::Title,
            }));
        }

        if let Some(note_id) = resolve_unique_note_match(
            trimmed,
            "note aliases",
            collect_note_aliases_matching(&conn, &normalized)?,
        )? {
            return Ok(Some(ResolvedNoteReference {
                note_id,
                kind: NoteReferenceMatchKind::Alias,
            }));
        }

        Ok(None)
    }

    /// The notes stored links can resolve to, with their titles and aliases.
    pub fn link_targets(&self) -> Result<LinkTargets> {
        let conn = self.connection()?;
        load_link_targets(&conn)
    }

    /// Resolve every stored WikiLink again against the notes now in the index.
    ///
    /// Only the target and reason change; raw text, heading, and display text
    /// stay as extracted, and no note is re-read. Returns how many links changed.
    pub fn refresh_link_targets(&self) -> Result<usize> {
        let mut conn = self.connection_for_thread()?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("failed to start link refresh transaction")?;
        let targets = load_link_targets(&tx)?;

        let mut changed = Vec::new();
        {
            let mut stmt =
                tx.prepare("SELECT rowid, raw_text, target_id, reason FROM note_links")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let raw: String = row.get(1)?;
                let stored_target: Option<String> = row.get(2)?;
                let stored_reason: String = row.get(3)?;
                let (target, reason) = match WikiLink::parse(&raw) {
                    Some(link) => targets.resolve(&link.target),
                    None => (None, LinkReason::Unresolved),
                };
                if target != stored_target || reason.as_str() != stored_reason {
                    changed.push((row.get::<_, i64>(0)?, target, reason));
                }
            }
        }

        for (rowid, target, reason) in &changed {
            tx.execute(
                "UPDATE note_links SET target_id = ?1, reason = ?2 WHERE rowid = ?3",
                params![target.as_deref(), reason.as_str(), rowid],
            )
            .context("failed to update link resolution")?;
        }
        tx.commit()
            .context("failed to commit link refresh transaction")?;
        Ok(changed.len())
    }

    /// Remove a note and all associated text, metadata, link, and vector rows.
    pub fn remove_note(&self, note_id: &str) -> Result<bool> {
        let mut conn = self.connection_for_thread()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to start removal transaction")?;

        let embeddings_present = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [EMBEDDING_TABLE_NAME],
                |_| Ok(()),
            )
            .optional()
            .context("failed to inspect embedding table during note removal")?
            .is_some();
        if embeddings_present {
            tx.execute(
                &format!("DELETE FROM {EMBEDDING_TABLE_NAME} WHERE note_id = ?1"),
                [note_id],
            )
            .context("failed to remove note from vector index")?;
        }

        remove_fts_row(&tx, note_id)?;
        let affected = tx
            .execute("DELETE FROM notes WHERE id = ?1", [note_id])
            .context("failed to remove note row")?;

        if affected > 0 {
            tx.execute(
                "UPDATE note_links SET target_id = NULL, reason = ?2 WHERE target_id = ?1",
                params![note_id, LinkReason::Unresolved.as_str()],
            )
            .context("failed to clear backlinks for removed note")?;
        }

        tx.commit()
            .context("failed to commit removal transaction")?;
        Ok(affected > 0)
    }

    /// Replace all indexed metrics rows for a single file.
    pub fn upsert_metrics_file(
        &self,
        relative_path: &str,
        file_modified_at: DateTime<Utc>,
        rows: &[ParsedMetricRow],
        indexed_at: DateTime<Utc>,
    ) -> Result<()> {
        let mut conn = self.connection_for_thread()?;
        let tx = conn.transaction().context("failed to start transaction")?;
        clear_metrics_file_rows(&tx, relative_path)?;

        let record_count = rows
            .iter()
            .filter(|row| row.record.is_some() && !row.has_errors())
            .count() as i64;
        let warning_count = rows
            .iter()
            .flat_map(|row| &row.issues)
            .filter(|issue| issue.severity == MetricIssueSeverity::Warning)
            .count() as i64;
        let error_count = rows
            .iter()
            .flat_map(|row| &row.issues)
            .filter(|issue| issue.severity == MetricIssueSeverity::Error)
            .count() as i64;

        tx.execute(
            "INSERT INTO metric_files (
                relative_path,
                file_modified_at,
                indexed_at,
                row_count,
                record_count,
                warning_count,
                error_count,
                content_fingerprint
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(relative_path) DO UPDATE SET
                file_modified_at = excluded.file_modified_at,
                indexed_at = excluded.indexed_at,
                row_count = excluded.row_count,
                record_count = excluded.record_count,
                warning_count = excluded.warning_count,
                error_count = excluded.error_count,
                content_fingerprint = excluded.content_fingerprint",
            params![
                relative_path,
                file_modified_at.timestamp_micros(),
                indexed_at.timestamp_micros(),
                rows.len() as i64,
                record_count,
                warning_count,
                error_count,
                metrics_rows_fingerprint(rows),
            ],
        )
        .context("failed to upsert metric file row")?;

        for row in rows {
            if !row.has_errors() {
                if let Some(record) = &row.record {
                    let context_json = record
                        .context
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .context("failed to serialise metric context")?;
                    let tags_json = if record.tags.is_empty() {
                        None
                    } else {
                        Some(
                            serde_json::to_string(&record.tags)
                                .context("failed to serialise metric tags")?,
                        )
                    };
                    let extra_fields_json = if record.extra_fields.is_empty() {
                        None
                    } else {
                        Some(
                            serde_json::to_string(&record.extra_fields)
                                .context("failed to serialise metric extra fields")?,
                        )
                    };
                    let date_micros = record.date.and_then(date_to_micros);

                    tx.execute(
                        "INSERT INTO metric_records (
                            source_file,
                            source_line,
                            id,
                            ts,
                            ts_utc,
                            key,
                            value,
                            source,
                            date,
                            date_micros,
                            unit,
                            origin_id,
                            note,
                            context_json,
                            tags_json,
                            raw_line,
                            validation_status,
                            extra_fields_json
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                        params![
                            relative_path,
                            row.line_number as i64,
                            &record.id,
                            record.ts.to_rfc3339(),
                            record.ts.with_timezone(&Utc).timestamp_micros(),
                            &record.key,
                            record.value,
                            &record.source,
                            record.date.map(|value| value.to_string()),
                            date_micros,
                            record.unit.as_deref(),
                            record.origin_id.as_deref(),
                            record.note.as_deref(),
                            context_json.as_deref(),
                            tags_json.as_deref(),
                            &row.raw_line,
                            metric_validation_status(row),
                            extra_fields_json.as_deref(),
                        ],
                    )
                    .context("failed to insert metric record row")?;
                }
            }

            for (ordinal, issue) in row.issues.iter().enumerate() {
                tx.execute(
                    "INSERT INTO metric_issues (
                        source_file,
                        source_line,
                        issue_ordinal,
                        severity,
                        code,
                        field,
                        message
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        relative_path,
                        row.line_number as i64,
                        ordinal as i64,
                        metric_issue_severity(issue.severity),
                        metric_issue_code(issue.code),
                        issue.field.as_deref(),
                        &issue.message,
                    ],
                )
                .context("failed to insert metric issue row")?;
            }
        }

        tx.commit()
            .context("failed to commit metrics indexing transaction")
    }

    /// Remove a metrics file and associated rows from the index.
    pub fn remove_metrics_file(&self, relative_path: &str) -> Result<bool> {
        let mut conn = self.connection_for_thread()?;
        let tx = conn
            .transaction()
            .context("failed to start metrics removal transaction")?;
        tx.execute(
            "DELETE FROM metric_links WHERE source_file = ?1",
            [relative_path],
        )
        .context("failed to remove metric links")?;
        tx.execute(
            "DELETE FROM metric_issues WHERE source_file = ?1",
            [relative_path],
        )
        .context("failed to remove metric issues")?;
        tx.execute(
            "DELETE FROM metric_records WHERE source_file = ?1",
            [relative_path],
        )
        .context("failed to remove metric records")?;
        let affected = tx
            .execute(
                "DELETE FROM metric_files WHERE relative_path = ?1",
                [relative_path],
            )
            .context("failed to remove metric file row")?;
        tx.commit()
            .context("failed to commit metrics removal transaction")?;
        Ok(affected > 0)
    }

    /// Upsert the supplied note content and metadata into the index.
    pub fn upsert_note(
        &self,
        note: &NoteRecord,
        extraction: &MetadataExtraction,
        resolved_links: &[LinkResolutionRecord],
        indexed_at: DateTime<Utc>,
    ) -> Result<()> {
        let mut conn = self.connection_for_thread()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to start transaction")?;

        remove_fts_row(&tx, &note.id)?;
        let fts_content = format_content_for_fts(note);
        let fts_metadata = format_metadata_for_fts(note, &extraction.metadata);
        tx.execute(
            "INSERT INTO notes_fts (id, content, metadata) VALUES (?1, ?2, ?3)",
            params![&note.id, fts_content, fts_metadata],
        )
        .context("failed to insert FTS row")?;
        let fts_rowid = tx.last_insert_rowid();

        tx.execute(
            "INSERT INTO notes (id, title, relative_path, file_modified_at, indexed_at, created_at, content_fingerprint, fts_rowid)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                 title = excluded.title,
                 relative_path = excluded.relative_path,
                 file_modified_at = excluded.file_modified_at,
                 indexed_at = excluded.indexed_at,
                 content_fingerprint = excluded.content_fingerprint,
                 fts_rowid = excluded.fts_rowid",
            params![
                &note.id,
                note.title.as_deref(),
                note.relative_path.to_string_lossy(),
                note.file_modified_at.timestamp_micros(),
                indexed_at.timestamp_micros(),
                note.created_at.map(|dt| dt.timestamp_micros()),
                note.content_fingerprint(),
                fts_rowid,
            ],
        )
        .context("failed to upsert notes row")?;

        tx.execute("DELETE FROM metadata WHERE note_id = ?1", [&note.id])
            .context("failed to clear metadata rows")?;
        for (key, value) in &extraction.metadata {
            let json =
                serde_json::to_string(value).context("failed to serialize metadata value")?;
            tx.execute(
                "INSERT INTO metadata (note_id, key, value) VALUES (?1, ?2, ?3)",
                params![&note.id, key, json],
            )
            .context("failed to insert metadata row")?;
        }

        tx.execute("DELETE FROM metadata_dates WHERE note_id = ?1", [&note.id])
            .context("failed to clear metadata date rows")?;
        for (key, micros) in collect_metadata_date_values(&extraction.metadata) {
            tx.execute(
                "INSERT INTO metadata_dates (note_id, key, value) VALUES (?1, ?2, ?3)",
                params![&note.id, key, micros],
            )
            .context("failed to insert metadata date row")?;
        }

        tx.execute("DELETE FROM note_links WHERE source_id = ?1", [&note.id])
            .context("failed to clear existing note links")?;
        for link in resolved_links {
            tx.execute(
                "INSERT INTO note_links (source_id, target_id, raw_text, display_text, heading, reason, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    &note.id,
                    link.target.as_deref(),
                    &link.raw,
                    link.display.as_deref(),
                    link.heading.as_deref(),
                    link.reason.as_str(),
                    indexed_at.timestamp_micros()
                ],
            )
            .context("failed to insert note link")?;
        }

        tx.commit().context("failed to commit indexing transaction")
    }

    /// Execute a full-text search query against the FTS index without additional filters.
    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<FtsMatch>> {
        self.search_fts_with_filters(query, limit, &QueryFilters::default(), &[])
    }

    /// Execute a full-text search query with optional filesystem and metadata filters.
    ///
    /// Notes matching any `excludes` FTS expression are dropped before `limit` applies.
    pub fn search_fts_with_filters(
        &self,
        query: &str,
        limit: usize,
        filters: &QueryFilters,
        excludes: &[String],
    ) -> Result<Vec<FtsMatch>> {
        let limit = limit.max(1) as i64;
        let conn = self.connection()?;

        let mut sql = String::from(
            "SELECT n.id, n.title, n.relative_path, bm25(notes_fts) AS rank,
                    snippet(notes_fts, 1, '[[', ']]', '...', 20) AS snippet
             FROM notes_fts
             JOIN notes n ON notes_fts.id = n.id
             WHERE notes_fts MATCH ?",
        );

        let mut params: Vec<SqlValue> = vec![SqlValue::from(query.to_string())];
        Self::append_filter_clauses(&mut sql, &mut params, filters);
        Self::append_exclusion_clauses(&mut sql, &mut params, excludes);

        sql.push_str(" ORDER BY rank ASC LIMIT ?");
        params.push(SqlValue::from(limit));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            let snippet: Option<String> = row.get(4)?;
            Ok(FtsMatch {
                note_id: row.get(0)?,
                title: row.get(1)?,
                relative_path: row.get(2)?,
                rank: row.get(3)?,
                snippet: snippet.filter(|value| !value.trim().is_empty()),
            })
        })?;

        let mut matches = Vec::new();
        for row in rows {
            matches.push(row?);
        }

        Ok(matches)
    }

    /// Return the subset of `note_ids` that satisfy the supplied filters.
    pub fn filter_note_ids(
        &self,
        note_ids: &[String],
        filters: &QueryFilters,
    ) -> Result<HashSet<String>> {
        if filters.is_empty() || note_ids.is_empty() {
            return Ok(note_ids.iter().cloned().collect());
        }

        let conn = self.connection()?;
        let placeholders = vec!["?"; note_ids.len()].join(", ");
        let mut sql = format!("SELECT n.id FROM notes n WHERE n.id IN ({placeholders})");
        let mut params: Vec<SqlValue> = note_ids.iter().cloned().map(SqlValue::from).collect();

        Self::append_filter_clauses(&mut sql, &mut params, filters);
        sql.push_str(" GROUP BY n.id");

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            row.get::<_, String>(0)
        })?;

        let mut allowed = HashSet::new();
        for row in rows {
            allowed.insert(row?);
        }

        Ok(allowed)
    }

    /// Retrieve note identifiers that match an FTS expression without limit.
    pub fn matching_note_ids(&self, query: &str) -> Result<HashSet<String>> {
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare("SELECT n.id FROM notes_fts JOIN notes n ON notes_fts.id = n.id WHERE notes_fts MATCH ?")
            .context("failed to prepare FTS id query")?;
        let rows = stmt.query_map(params![query], |row| row.get::<_, String>(0))?;
        let mut ids = HashSet::new();
        for row in rows {
            ids.insert(row?);
        }
        Ok(ids)
    }

    /// Retrieve note identifiers that satisfy the supplied filters, ordered by modified time.
    ///
    /// Notes matching any `excludes` FTS expression are dropped before `limit` applies.
    pub fn notes_for_filters(
        &self,
        filters: &QueryFilters,
        excludes: &[String],
        limit: usize,
    ) -> Result<Vec<String>> {
        let mut sql = String::from("SELECT n.id FROM notes n WHERE 1 = 1");
        let mut params: Vec<SqlValue> = Vec::new();
        Self::append_filter_clauses(&mut sql, &mut params, filters);
        Self::append_exclusion_clauses(&mut sql, &mut params, excludes);
        sql.push_str(" ORDER BY n.file_modified_at DESC, n.id ASC");

        let limit = limit.max(1) as i64;
        sql.push_str(" LIMIT ?");
        params.push(SqlValue::from(limit));

        let conn = self.connection()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            row.get::<_, String>(0)
        })?;

        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }

        Ok(ids)
    }

    fn append_filter_clauses(sql: &mut String, params: &mut Vec<SqlValue>, filters: &QueryFilters) {
        if let Some(range) = &filters.modified {
            if let Some(start) = range.lower_bound_micros() {
                sql.push_str(" AND n.file_modified_at >= ?");
                params.push(SqlValue::from(start));
            }
            if let Some(end) = range.upper_bound_micros() {
                sql.push_str(" AND n.file_modified_at <= ?");
                params.push(SqlValue::from(end));
            }
        }

        if let Some(range) = &filters.created {
            if let Some(start) = range.lower_bound_micros() {
                sql.push_str(" AND n.created_at >= ?");
                params.push(SqlValue::from(start));
            }
            if let Some(end) = range.upper_bound_micros() {
                sql.push_str(" AND n.created_at <= ?");
                params.push(SqlValue::from(end));
            }
        }

        for (field, range) in &filters.metadata_dates {
            sql.push_str(" AND EXISTS (SELECT 1 FROM metadata_dates md WHERE md.note_id = n.id AND md.key = ?");
            params.push(SqlValue::from(field.clone()));

            if let Some(start) = range.lower_bound_micros() {
                sql.push_str(" AND md.value >= ?");
                params.push(SqlValue::from(start));
            }
            if let Some(end) = range.upper_bound_micros() {
                sql.push_str(" AND md.value <= ?");
                params.push(SqlValue::from(end));
            }

            sql.push(')');
        }
    }

    fn append_exclusion_clauses(sql: &mut String, params: &mut Vec<SqlValue>, excludes: &[String]) {
        for expr in excludes {
            sql.push_str(" AND n.id NOT IN (SELECT id FROM notes_fts WHERE notes_fts MATCH ?)");
            params.push(SqlValue::from(expr.clone()));
        }
    }

    /// Load metadata maps for a collection of note identifiers.
    pub fn metadata_for_notes(&self, note_ids: &[String]) -> Result<HashMap<String, MetadataMap>> {
        let mut result: HashMap<String, MetadataMap> = HashMap::new();
        if note_ids.is_empty() {
            return Ok(result);
        }

        let conn = self.connection()?;
        let placeholders = vec!["?"; note_ids.len()].join(", ");
        let sql =
            format!("SELECT note_id, key, value FROM metadata WHERE note_id IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(note_ids.iter().map(|id| id.as_str())),
            |row| {
                let note_id: String = row.get(0)?;
                let key: String = row.get(1)?;
                let raw_value: String = row.get(2)?;
                Ok((note_id, key, raw_value))
            },
        )?;

        for row in rows {
            let (note_id, key, raw_value) = row?;
            let value: Value = serde_json::from_str(&raw_value).with_context(|| {
                format!("failed to deserialize metadata value for {note_id}:{key}")
            })?;
            result.entry(note_id).or_default().insert(key, value);
        }

        Ok(result)
    }

    /// Retrieve the stored titles for the supplied note identifiers.
    pub fn titles_for_notes(&self, note_ids: &[String]) -> Result<HashMap<String, Option<String>>> {
        let mut result: HashMap<String, Option<String>> = HashMap::new();
        if note_ids.is_empty() {
            return Ok(result);
        }

        let conn = self.connection()?;
        let placeholders = vec!["?"; note_ids.len()].join(", ");
        let sql = format!("SELECT id, title FROM notes WHERE id IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(note_ids.iter().map(|id| id.as_str())),
            |row| {
                let id: String = row.get(0)?;
                let title: Option<String> = row.get(1)?;
                Ok((id, title))
            },
        )?;

        for row in rows {
            let (id, title) = row?;
            result.insert(id, title);
        }

        Ok(result)
    }

    /// Resolve relative paths for the supplied note identifiers.
    pub fn relative_paths_for_notes(&self, note_ids: &[String]) -> Result<HashMap<String, String>> {
        let mut result: HashMap<String, String> = HashMap::new();
        if note_ids.is_empty() {
            return Ok(result);
        }

        let conn = self.connection()?;
        let placeholders = vec!["?"; note_ids.len()].join(", ");
        let sql = format!("SELECT id, relative_path FROM notes WHERE id IN ({placeholders})");

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(note_ids.iter().map(|id| id.as_str())),
            |row| {
                let id: String = row.get(0)?;
                let relative_path: String = row.get(1)?;
                Ok((id, relative_path))
            },
        )?;

        for row in rows {
            let (id, relative_path) = row?;
            result.insert(id, relative_path);
        }

        Ok(result)
    }

    /// Fetch a brief excerpt of the note content for preview purposes.
    pub fn note_excerpt(&self, note_id: &str, limit: usize) -> Result<Option<String>> {
        let conn = self.connection()?;
        let content: Option<String> = conn
            .query_row(
                "SELECT COALESCE(
                (SELECT content FROM notes_fts WHERE rowid = n.fts_rowid AND id = n.id),
                (SELECT content FROM notes_fts WHERE id = n.id)
             ) FROM notes n WHERE n.id = ?1",
                [note_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        let excerpt = content.map(|text| {
            if text.len() > limit {
                let mut truncated = text.chars().take(limit).collect::<String>();
                if !truncated.ends_with("...") {
                    truncated.push_str("...");
                }
                truncated
            } else {
                text
            }
        });

        Ok(excerpt)
    }
}

fn init_connection(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(())
}

fn remove_fts_row(conn: &Connection, note_id: &str) -> Result<()> {
    let key: Option<Option<i64>> = conn
        .query_row(
            "SELECT fts_rowid FROM notes WHERE id = ?1",
            [note_id],
            |row| row.get(0),
        )
        .optional()?;
    // A daemon started before the upgrade can still insert or move FTS rows.
    match key {
        None => return Ok(()),
        Some(Some(rowid))
            if conn.execute(
                "DELETE FROM notes_fts WHERE rowid = ?1 AND id = ?2",
                params![rowid, note_id],
            )? > 0 =>
        {
            return Ok(());
        }
        _ => {}
    }
    conn.execute("DELETE FROM notes_fts WHERE id = ?1", [note_id])
        .context("failed to remove stale full-text entry")?;
    Ok(())
}

/// Keep the same file so other open connections see the upgrade. Recheck
/// the version under the write lock in case another opener finished it.
fn initialise_schema(path: &Path, access: SchemaAccess) -> Result<()> {
    let mut conn = Connection::open(path).context("failed to open database file")?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .context("failed to set SQLite busy timeout")?;
    let stored = stored_schema_version(&conn)?;
    // The bundled SQLite enforces foreign keys by default, and then dropping a
    // parent table first deletes its rows one by one through every cascade.
    conn.pragma_update(None, "foreign_keys", false)
        .context("failed to disable foreign keys for schema initialisation")?;
    enable_wal(&conn).context("failed to enable WAL journal mode")?;

    if stored == INDEX_SCHEMA_VERSION {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("failed to lock database for schema initialisation")?;
    let stored = stored_schema_version(&tx)?;
    if stored == INDEX_SCHEMA_VERSION {
        return Ok(());
    }

    if stored == 7 {
        tx.execute_batch(
            "ALTER TABLE notes ADD COLUMN fts_rowid INTEGER;
             UPDATE notes SET fts_rowid = f.rowid FROM notes_fts AS f WHERE notes.id = f.id;",
        )
        .context("failed to map existing full-text rows")?;
        tx.pragma_update(None, "user_version", INDEX_SCHEMA_VERSION)?;
        return tx.commit().context("failed to commit full-text upgrade");
    }
    if access == SchemaAccess::Client
        && (stored != 0
            || tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table')",
                [],
                |row| row.get::<_, bool>(0),
            )?)
    {
        bail!(
            "index schema {stored} requires a rebuild. Restart the indexer with 'arrowhead index restart'"
        );
    }
    let dropped = drop_tables(&tx)?;
    if dropped > 0 {
        info!(
            path = %path.display(),
            stored_version = stored,
            expected_version = INDEX_SCHEMA_VERSION,
            dropped_tables = dropped,
            "rebuilding index database in place due to schema version mismatch"
        );
    }
    apply_migrations(&tx)?;
    tx.commit()
        .context("failed to commit schema initialisation")
}

/// Switch the database to WAL, which persists in the file.
///
/// Converting a new file reads its header and then upgrades to the write lock.
/// When another opener holds that lock while converting the same file, SQLite
/// fails the upgrade at once instead of calling the busy handler. An empty
/// write transaction waits for that opener; the second attempt then finds the
/// file in WAL mode and only reads.
fn enable_wal(conn: &Connection) -> rusqlite::Result<()> {
    match conn.pragma_update(None, "journal_mode", "WAL") {
        Err(err) if err.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")?;
            conn.pragma_update(None, "journal_mode", "WAL")
        }
        result => result,
    }
}

/// The schema version stored in the database. Fails on a newer version,
/// because a newer release owns those tables and may be using them now.
fn stored_schema_version(conn: &Connection) -> Result<i32> {
    let stored: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .context("failed to read SQLite user_version pragma")?;
    if stored > INDEX_SCHEMA_VERSION {
        bail!(
            "index schema version {stored} is newer than version {INDEX_SCHEMA_VERSION}, \
             the newest this arrowhead supports; upgrade arrowhead to open this index"
        );
    }
    Ok(stored)
}

/// Drop every table, virtual tables first so each removes its own shadow
/// tables. Returns how many tables were dropped.
fn drop_tables(conn: &Connection) -> Result<usize> {
    let mut dropped = 0;
    for kind in ["virtual", "table"] {
        let names = {
            let mut stmt = conn.prepare(
                "SELECT name FROM pragma_table_list
                 WHERE schema = 'main' AND type = ?1 AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
            )?;
            stmt.query_map([kind], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for name in names {
            conn.execute(&format!("DROP TABLE \"{}\"", name.replace('"', "\"\"")), [])
                .with_context(|| format!("failed to drop table {name}"))?;
            dropped += 1;
        }
    }
    Ok(dropped)
}

fn apply_migrations(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS notes (
            id TEXT PRIMARY KEY,
            title TEXT,
            relative_path TEXT NOT NULL,
            file_modified_at INTEGER NOT NULL,
            indexed_at INTEGER NOT NULL,
            created_at INTEGER,
            content_fingerprint TEXT NOT NULL,
            fts_rowid INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_notes_relative_path ON notes(relative_path);

        CREATE TABLE IF NOT EXISTS metadata (
            note_id TEXT NOT NULL,
            key TEXT NOT NULL,
            value TEXT NOT NULL,
            FOREIGN KEY(note_id) REFERENCES notes(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_metadata_note_key ON metadata(note_id, key);
        CREATE INDEX IF NOT EXISTS idx_metadata_key ON metadata(key);

        CREATE TABLE IF NOT EXISTS metadata_dates (
            note_id TEXT NOT NULL,
            key TEXT NOT NULL,
            value INTEGER NOT NULL,
            FOREIGN KEY(note_id) REFERENCES notes(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_metadata_dates_note_key ON metadata_dates(note_id, key);
        CREATE INDEX IF NOT EXISTS idx_metadata_dates_key_value ON metadata_dates(key, value, note_id);

        CREATE TABLE IF NOT EXISTS note_links (
            source_id TEXT NOT NULL,
            target_id TEXT,
            raw_text TEXT NOT NULL,
            display_text TEXT,
            heading TEXT,
            reason TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            FOREIGN KEY(source_id) REFERENCES notes(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_note_links_source ON note_links(source_id);
        CREATE INDEX IF NOT EXISTS idx_note_links_target ON note_links(target_id);

        CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5(
            id UNINDEXED,
            content,
            metadata,
            tokenize = 'porter unicode61',
            columnsize = 0
        );

        CREATE TABLE IF NOT EXISTS embedding_metadata (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            model_id TEXT NOT NULL,
            repository TEXT NOT NULL,
            dimension INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS metric_files (
            relative_path TEXT PRIMARY KEY,
            file_modified_at INTEGER NOT NULL,
            indexed_at INTEGER NOT NULL,
            row_count INTEGER NOT NULL,
            record_count INTEGER NOT NULL,
            warning_count INTEGER NOT NULL,
            error_count INTEGER NOT NULL,
            content_fingerprint TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS metric_records (
            source_file TEXT NOT NULL,
            source_line INTEGER NOT NULL,
            id TEXT NOT NULL,
            ts TEXT NOT NULL,
            ts_utc INTEGER NOT NULL,
            key TEXT NOT NULL,
            value REAL NOT NULL,
            source TEXT NOT NULL,
            date TEXT,
            date_micros INTEGER,
            unit TEXT,
            origin_id TEXT,
            note TEXT,
            context_json TEXT,
            tags_json TEXT,
            raw_line TEXT NOT NULL,
            validation_status TEXT NOT NULL,
            extra_fields_json TEXT,
            PRIMARY KEY (source_file, source_line),
            FOREIGN KEY(source_file) REFERENCES metric_files(relative_path) ON DELETE CASCADE
        );

        CREATE UNIQUE INDEX IF NOT EXISTS idx_metric_records_id ON metric_records(id);
        CREATE INDEX IF NOT EXISTS idx_metric_records_origin_id ON metric_records(origin_id);
        CREATE INDEX IF NOT EXISTS idx_metric_records_key_ts ON metric_records(key, ts_utc DESC);
        CREATE INDEX IF NOT EXISTS idx_metric_records_source_ts ON metric_records(source, ts_utc DESC);
        CREATE INDEX IF NOT EXISTS idx_metric_records_date ON metric_records(date_micros, key);

        CREATE TABLE IF NOT EXISTS metric_issues (
            source_file TEXT NOT NULL,
            source_line INTEGER NOT NULL,
            issue_ordinal INTEGER NOT NULL,
            severity TEXT NOT NULL,
            code TEXT NOT NULL,
            field TEXT,
            message TEXT NOT NULL,
            PRIMARY KEY (source_file, source_line, issue_ordinal),
            FOREIGN KEY(source_file) REFERENCES metric_files(relative_path) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_metric_issues_severity ON metric_issues(severity, code);

        CREATE TABLE IF NOT EXISTS metric_links (
            source_file TEXT NOT NULL,
            source_line INTEGER NOT NULL,
            link_kind TEXT NOT NULL,
            target_kind TEXT NOT NULL,
            target_value TEXT NOT NULL,
            reason TEXT,
            confidence REAL,
            evidence_json TEXT,
            PRIMARY KEY (source_file, source_line, link_kind, target_kind, target_value),
            FOREIGN KEY(source_file, source_line) REFERENCES metric_records(source_file, source_line) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_metric_links_target ON metric_links(target_kind, target_value);
        "#,
    )
    .context("failed to apply schema migrations")?;

    conn.pragma_update(None, "user_version", INDEX_SCHEMA_VERSION)
        .context("failed to set schema version")
}

fn ensure_sqlite_vec_registered() -> Result<()> {
    SQLITE_VEC_REGISTER.call_once(|| unsafe {
        type ExtensionEntry = unsafe extern "C" fn(
            *mut rusqlite::ffi::sqlite3,
            *mut *mut std::os::raw::c_char,
            *const rusqlite::ffi::sqlite3_api_routines,
        ) -> i32;

        let entry: ExtensionEntry = std::mem::transmute::<*const (), ExtensionEntry>(
            sqlite_vec::sqlite3_vec_init as *const (),
        );

        let rc = rusqlite::ffi::sqlite3_auto_extension(Some(entry));
        SQLITE_VEC_STATUS.store(rc, Ordering::SeqCst);
    });

    let rc = SQLITE_VEC_STATUS.load(Ordering::SeqCst);
    if rc != rusqlite::ffi::SQLITE_OK {
        Err(anyhow!(
            "failed to register sqlite-vec extension (sqlite rc {rc})"
        ))
    } else {
        Ok(())
    }
}

/// Connection handle tied to a worker thread for SQLite reuse.
pub struct ThreadConnection {
    id: usize,
    conn: Option<PooledConnection<SqliteConnectionManager>>,
}

impl std::ops::Deref for ThreadConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn
            .as_ref()
            .expect("thread connection missing handle")
    }
}

impl std::ops::DerefMut for ThreadConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn
            .as_mut()
            .expect("thread connection missing handle")
    }
}

impl Drop for ThreadConnection {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            THREAD_CONNECTIONS.with(|cell| {
                let mut map = cell.borrow_mut();
                map.entry(self.id).or_default().push(conn);
            });
        }
    }
}

/// Result row produced by the FTS search query.
#[derive(Debug, Clone, PartialEq)]
pub struct FtsMatch {
    /// Identifier for the note.
    pub note_id: String,
    /// Optional note title.
    pub title: Option<String>,
    /// Relative path on disk.
    pub relative_path: String,
    /// BM25 rank (lower is better).
    pub rank: f64,
    /// Highlighted content snippet.
    pub snippet: Option<String>,
}

fn from_micros(micros: i64) -> Result<DateTime<Utc>> {
    let seconds = micros.div_euclid(1_000_000);
    let micros_part = micros.rem_euclid(1_000_000) as u32;
    Utc.timestamp_opt(seconds, micros_part * 1_000)
        .single()
        .context("invalid timestamp stored in database")
}

fn clear_metrics_file_rows(tx: &Transaction<'_>, relative_path: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM metric_links WHERE source_file = ?1",
        [relative_path],
    )
    .context("failed to clear metric links")?;
    tx.execute(
        "DELETE FROM metric_issues WHERE source_file = ?1",
        [relative_path],
    )
    .context("failed to clear metric issues")?;
    tx.execute(
        "DELETE FROM metric_records WHERE source_file = ?1",
        [relative_path],
    )
    .context("failed to clear metric records")?;
    tx.execute(
        "DELETE FROM metric_files WHERE relative_path = ?1",
        [relative_path],
    )
    .context("failed to clear metric file row")?;
    Ok(())
}

fn date_to_micros(date: NaiveDate) -> Option<i64> {
    date.and_hms_opt(0, 0, 0)
        .map(|value| value.and_utc().timestamp_micros())
}

fn collect_note_ids_matching(conn: &Connection, normalized: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT id FROM notes ORDER BY id ASC")
        .context("failed to prepare note id lookup")?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .context("failed to query note ids")?;

    let mut matches = Vec::new();
    for row in rows {
        let id = row.context("failed to load indexed note id")?;
        if normalise_link_lookup(&id) == normalized {
            matches.push(id);
        }
    }
    Ok(matches)
}

fn collect_note_titles_matching(conn: &Connection, normalized: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT id, title FROM notes WHERE title IS NOT NULL ORDER BY id ASC")
        .context("failed to prepare note title lookup")?;
    let mut rows = stmt.query([]).context("failed to query note titles")?;

    let mut matches = Vec::new();
    while let Some(row) = rows.next().context("failed to iterate note titles")? {
        let id: String = row.get(0).context("failed to load note id")?;
        let title: String = row.get(1).context("failed to load note title")?;
        if normalise_link_lookup(&title) == normalized {
            matches.push(id);
        }
    }
    Ok(matches)
}

fn collect_note_aliases_matching(conn: &Connection, normalized: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT note_id, value FROM metadata WHERE key = 'aliases' ORDER BY note_id ASC")
        .context("failed to prepare note alias lookup")?;
    let mut rows = stmt.query([]).context("failed to query note aliases")?;

    let mut matches = Vec::new();
    while let Some(row) = rows.next().context("failed to iterate note aliases")? {
        let note_id: String = row.get(0).context("failed to load note id")?;
        let raw_value: String = row.get(1).context("failed to load alias metadata")?;
        match serde_json::from_str::<Value>(&raw_value)? {
            Value::Array(items) => {
                if items.iter().any(|item| {
                    item.as_str().map(normalise_link_lookup).as_deref() == Some(normalized)
                }) {
                    matches.push(note_id);
                }
            }
            Value::Null => {}
            _ => {
                debug!(
                    note_id = %note_id,
                    "skipping non-array aliases metadata while resolving note reference"
                );
            }
        }
    }
    Ok(matches)
}

fn resolve_unique_note_match(
    candidate: &str,
    label: &str,
    mut matches: Vec<String>,
) -> Result<Option<String>> {
    matches.sort();
    matches.dedup();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => Err(anyhow!(
            "note reference `{candidate}` is ambiguous; it matches multiple {label}: {}",
            matches.join(", ")
        )),
    }
}

fn metric_validation_status(row: &ParsedMetricRow) -> &'static str {
    match row.validation_status() {
        MetricValidationStatus::Valid => "valid",
        MetricValidationStatus::Warning => "warning",
        MetricValidationStatus::Invalid => "invalid",
    }
}

fn metric_issue_severity(severity: MetricIssueSeverity) -> &'static str {
    match severity {
        MetricIssueSeverity::Warning => "warning",
        MetricIssueSeverity::Error => "error",
    }
}

fn metric_issue_code(code: MetricIssueCode) -> &'static str {
    match code {
        MetricIssueCode::InvalidJson => "invalid_json",
        MetricIssueCode::InvalidRowType => "invalid_row_type",
        MetricIssueCode::InvalidId => "invalid_id",
        MetricIssueCode::InvalidTimestamp => "invalid_timestamp",
        MetricIssueCode::InvalidKey => "invalid_key",
        MetricIssueCode::InvalidValue => "invalid_value",
        MetricIssueCode::InvalidSource => "invalid_source",
        MetricIssueCode::InvalidDate => "invalid_date",
        MetricIssueCode::InvalidUnit => "invalid_unit",
        MetricIssueCode::InvalidOriginId => "invalid_origin_id",
        MetricIssueCode::InvalidNote => "invalid_note",
        MetricIssueCode::InvalidContext => "invalid_context",
        MetricIssueCode::InvalidTags => "invalid_tags",
        MetricIssueCode::UnknownField => "unknown_field",
        MetricIssueCode::UnknownMetricKey => "unknown_metric_key",
        MetricIssueCode::UnknownUnit => "unknown_unit",
        MetricIssueCode::UnitMismatch => "unit_mismatch",
        MetricIssueCode::DuplicateId => "duplicate_id",
        MetricIssueCode::DuplicateOriginId => "duplicate_origin_id",
    }
}

fn like_pattern(value: &str) -> String {
    format!("%{}%", value.trim().to_ascii_lowercase())
}

fn load_metric_record_entry(
    conn: &Connection,
    source_file: &str,
    source_line: usize,
) -> Result<MetricRecordEntry> {
    let row = conn
        .query_row(
            "SELECT id, ts, key, value, source, date, unit, origin_id, note, context_json, tags_json, raw_line, validation_status, extra_fields_json
             FROM metric_records
             WHERE source_file = ?1 AND source_line = ?2",
            params![source_file, source_line as i64],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, Option<String>>(13)?,
                ))
            },
        )
        .with_context(|| {
            format!(
                "failed to load metric record {source_file}:{source_line}"
            )
        })?;

    let (
        id,
        ts,
        key,
        value,
        source,
        date,
        unit,
        origin_id,
        note,
        context_json,
        tags_json,
        raw_line,
        validation_status,
        extra_fields_json,
    ) = row;

    let context = context_json
        .as_deref()
        .map(serde_json::from_str::<serde_json::Map<String, Value>>)
        .transpose()
        .with_context(|| {
            format!("failed to parse stored metric context for {source_file}:{source_line}")
        })?;
    let tags = tags_json
        .as_deref()
        .map(serde_json::from_str::<Vec<String>>)
        .transpose()
        .with_context(|| {
            format!("failed to parse stored metric tags for {source_file}:{source_line}")
        })?
        .unwrap_or_default();
    let extra_fields = extra_fields_json
        .as_deref()
        .map(serde_json::from_str::<BTreeMap<String, Value>>)
        .transpose()
        .with_context(|| {
            format!("failed to parse stored metric extra fields for {source_file}:{source_line}")
        })?
        .unwrap_or_default();

    Ok(MetricRecordEntry {
        source_file: source_file.into(),
        source_line,
        record: MetricRecord {
            id,
            ts: DateTime::parse_from_rfc3339(&ts).with_context(|| {
                format!("failed to parse stored metric timestamp for {source_file}:{source_line}")
            })?,
            key,
            value,
            source,
            date: date
                .as_deref()
                .map(|value| NaiveDate::parse_from_str(value, "%Y-%m-%d"))
                .transpose()
                .with_context(|| {
                    format!("failed to parse stored metric date for {source_file}:{source_line}")
                })?,
            unit,
            origin_id,
            note,
            context,
            tags,
            extra_fields,
        },
        raw_line,
        validation_status: parse_metric_validation_status(&validation_status)?,
        issues: load_metric_issues(conn, source_file, source_line)?,
    })
}

fn load_metric_issues(
    conn: &Connection,
    source_file: &str,
    source_line: usize,
) -> Result<Vec<MetricValidationIssue>> {
    let mut stmt = conn.prepare(
        "SELECT severity, code, field, message
         FROM metric_issues
         WHERE source_file = ?1 AND source_line = ?2
         ORDER BY issue_ordinal ASC",
    )?;
    let rows = stmt.query_map(params![source_file, source_line as i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;

    let mut issues = Vec::new();
    for row in rows {
        let (severity, code, field, message) = row?;
        issues.push(MetricValidationIssue {
            severity: parse_metric_issue_severity(&severity)?,
            code: parse_metric_issue_code(&code)?,
            field,
            message,
        });
    }
    Ok(issues)
}

fn parse_metric_validation_status(value: &str) -> Result<MetricValidationStatus> {
    match value {
        "valid" => Ok(MetricValidationStatus::Valid),
        "warning" => Ok(MetricValidationStatus::Warning),
        "invalid" => Ok(MetricValidationStatus::Invalid),
        _ => Err(anyhow!("unknown metric validation status `{value}`")),
    }
}

fn parse_metric_issue_severity(value: &str) -> Result<MetricIssueSeverity> {
    match value {
        "warning" => Ok(MetricIssueSeverity::Warning),
        "error" => Ok(MetricIssueSeverity::Error),
        _ => Err(anyhow!("unknown metric issue severity `{value}`")),
    }
}

fn parse_metric_issue_code(value: &str) -> Result<MetricIssueCode> {
    match value {
        "invalid_json" => Ok(MetricIssueCode::InvalidJson),
        "invalid_row_type" => Ok(MetricIssueCode::InvalidRowType),
        "invalid_id" => Ok(MetricIssueCode::InvalidId),
        "invalid_timestamp" => Ok(MetricIssueCode::InvalidTimestamp),
        "invalid_key" => Ok(MetricIssueCode::InvalidKey),
        "invalid_value" => Ok(MetricIssueCode::InvalidValue),
        "invalid_source" => Ok(MetricIssueCode::InvalidSource),
        "invalid_date" => Ok(MetricIssueCode::InvalidDate),
        "invalid_unit" => Ok(MetricIssueCode::InvalidUnit),
        "invalid_origin_id" => Ok(MetricIssueCode::InvalidOriginId),
        "invalid_note" => Ok(MetricIssueCode::InvalidNote),
        "invalid_context" => Ok(MetricIssueCode::InvalidContext),
        "invalid_tags" => Ok(MetricIssueCode::InvalidTags),
        "unknown_field" => Ok(MetricIssueCode::UnknownField),
        "unknown_metric_key" => Ok(MetricIssueCode::UnknownMetricKey),
        "unknown_unit" => Ok(MetricIssueCode::UnknownUnit),
        "unit_mismatch" => Ok(MetricIssueCode::UnitMismatch),
        "duplicate_id" => Ok(MetricIssueCode::DuplicateId),
        "duplicate_origin_id" => Ok(MetricIssueCode::DuplicateOriginId),
        _ => Err(anyhow!("unknown metric issue code `{value}`")),
    }
}

fn format_content_for_fts(note: &NoteRecord) -> String {
    let mut segments = Vec::new();
    segments.push(note.id.clone());

    if let Some(title) = &note.title {
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            segments.push(trimmed.to_string());
        }
    }

    segments.push(note.content.clone());
    segments.join("\n\n")
}

fn format_metadata_for_fts(note: &NoteRecord, metadata: &MetadataMap) -> String {
    let mut parts = Vec::new();

    if let Some(title) = &note.title {
        push_metadata_tokens(&mut parts, "title", title);
    }

    for (key, value) in metadata {
        append_metadata_value(&mut parts, key, value);
    }

    parts.join(" ")
}

fn append_metadata_value(parts: &mut Vec<String>, key: &str, value: &Value) {
    match value {
        Value::Null => {}
        Value::Bool(bool_value) => {
            let token = if *bool_value { "true" } else { "false" };
            push_metadata_tokens(parts, key, token);
        }
        Value::Number(number) => push_metadata_tokens(parts, key, &number.to_string()),
        Value::String(string) => push_metadata_tokens(parts, key, string),
        Value::Array(items) => {
            for item in items {
                append_metadata_value(parts, key, item);
            }
        }
        Value::Object(map) => {
            if let Ok(serialised) = serde_json::to_string(value) {
                push_metadata_tokens(parts, key, &serialised);
            }
            for (nested_key, nested_value) in map {
                let nested = format!("{key}.{nested_key}");
                append_metadata_value(parts, &nested, nested_value);
            }
        }
    }
}

fn push_metadata_tokens(parts: &mut Vec<String>, key: &str, raw_value: &str) {
    let trimmed = raw_value.trim();
    if trimmed.is_empty() {
        return;
    }

    parts.push(format!("{key}:{trimmed}"));
    parts.push(trimmed.to_string());
}

fn collect_metadata_date_values(metadata: &MetadataMap) -> Vec<(String, i64)> {
    let mut results = Vec::new();
    for (key, value) in metadata {
        collect_dates_from_value(key, value, &mut results);
    }
    results
}

fn collect_dates_from_value(key: &str, value: &Value, output: &mut Vec<(String, i64)>) {
    match value {
        Value::String(text) => {
            if let Ok(parsed) = parse_absolute_date(text) {
                output.push((key.to_string(), parsed.instant.timestamp_micros()));
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_dates_from_value(key, item, output);
            }
        }
        _ => {}
    }
}

/// Every indexed note with its title and the aliases from its frontmatter.
fn load_link_targets(conn: &Connection) -> Result<LinkTargets> {
    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT note_id, value FROM metadata WHERE key = 'aliases'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let note_id: String = row.get(0)?;
            let raw_value: String = row.get(1)?;
            match serde_json::from_str::<Value>(&raw_value)? {
                Value::Array(items) => aliases.entry(note_id).or_default().extend(
                    items
                        .into_iter()
                        .filter_map(|item| item.as_str().map(str::to_string)),
                ),
                Value::Null => {}
                _ => debug!(
                    note_id = %note_id,
                    "skipping non-array aliases metadata while loading link targets"
                ),
            }
        }
    }

    let mut targets = LinkTargets::default();
    let mut stmt = conn.prepare("SELECT id, title FROM notes")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let title: Option<String> = row.get(1)?;
        let note_aliases = aliases.get(&id).map(Vec::as_slice).unwrap_or_default();
        targets.insert_note(&id, title.as_deref(), note_aliases);
    }
    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{
        io::Cursor,
        path::{Path, PathBuf},
        sync::{Arc, Barrier},
        thread,
    };

    use chrono::Utc;
    use tempfile::TempDir;

    use crate::{
        graph::{LinkReason, LinkResolutionRecord},
        indexer::{Indexer, IndexerConfig},
        metadata::MetadataExtractor,
        metrics::parse_metrics_reader,
        vault::{Vault, VaultConfig},
    };

    #[test]
    fn link_refresh_waits_for_a_concurrent_writer_and_uses_its_committed_targets() {
        use std::{sync::mpsc, thread};

        let dir = tempfile::tempdir().expect("temp database");
        let database = Arc::new(IndexDatabase::open(dir.path().join("index.db")).expect("open"));
        let now = Utc::now();
        let source = NoteRecord::new("Source", "Source.md", now, "[[Shared]]".to_string());
        let mut target = NoteRecord::new("Target", "Target.md", now, String::new());
        target.title = Some("Shared".to_string());
        let mut current = NoteRecord::new("Current", "Current.md", now, String::new());
        current.title = Some("Other title".to_string());
        database
            .upsert_note(
                &source,
                &MetadataExtraction::default(),
                &[LinkResolutionRecord {
                    raw: "Shared".to_string(),
                    target: None,
                    display: None,
                    heading: None,
                    reason: LinkReason::Unresolved,
                }],
                now,
            )
            .expect("source");
        database
            .upsert_note(&target, &MetadataExtraction::default(), &[], now)
            .expect("target");
        database
            .upsert_note(&current, &MetadataExtraction::default(), &[], now)
            .expect("current target");

        let mut connection = database.connection().expect("writer connection");
        let writer = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("writer transaction");
        writer
            .execute(
                "UPDATE notes SET title = 'Old title' WHERE id = 'Target'",
                [],
            )
            .expect("change title");
        writer
            .execute("UPDATE notes SET title = 'Shared' WHERE id = 'Current'", [])
            .expect("move title");
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let reader_database = Arc::clone(&database);
        let refresh = thread::spawn(move || {
            started_tx.send(()).expect("signal refresh");
            result_tx
                .send(reader_database.refresh_link_targets())
                .expect("send refresh result");
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("refresh started");
        let early = result_rx.recv_timeout(Duration::from_millis(100));
        writer.commit().expect("commit concurrent change");
        let result = match early {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => result_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("refresh completed"),
            Err(error) => panic!("refresh disconnected: {error}"),
        };
        refresh.join().expect("refresh joins");
        assert_eq!(result.expect("refresh must survive a concurrent writer"), 1);
        let link: (Option<String>, String) = database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT target_id, reason FROM note_links WHERE source_id = 'Source'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("resolved link");
        assert_eq!(link, (Some("Current".to_string()), "title".to_string()));
    }

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("tests")
            .join("fixtures")
            .join("test-vault")
    }

    fn load_note(id: &str) -> NoteRecord {
        let vault =
            Vault::new(VaultConfig::new(fixture_root())).expect("fixture vault must initialise");
        vault
            .load_note(id)
            .unwrap_or_else(|_| panic!("expected note {id} to load"))
    }

    fn make_resolved_links(extraction: &MetadataExtraction) -> Vec<LinkResolutionRecord> {
        extraction
            .wikilinks
            .iter()
            .map(|link| LinkResolutionRecord {
                raw: link.raw.clone(),
                target: Some(link.target.clone()),
                display: link.display.clone(),
                heading: link.heading.clone(),
                reason: LinkReason::Direct,
            })
            .collect()
    }

    fn parse_metric_rows(contents: &str, relative_path: &str) -> Vec<ParsedMetricRow> {
        parse_metrics_reader(Cursor::new(contents), Path::new(relative_path))
            .expect("metrics rows parse")
    }

    fn temp_vault_with_indexed_notes(
        notes: &[(&str, &str)],
    ) -> (TempDir, Arc<Vault>, IndexDatabase) {
        let dir = TempDir::new().expect("tempdir");
        for (path, body) in notes {
            let absolute = dir.path().join(path);
            if let Some(parent) = absolute.parent() {
                fs::create_dir_all(parent).expect("create note parent");
            }
            fs::write(&absolute, body).expect("write note");
        }

        let vault =
            Arc::new(Vault::new(VaultConfig::new(dir.path().to_path_buf())).expect("vault opens"));
        let database =
            IndexDatabase::open(dir.path().join(".arrowhead/index.db")).expect("database opens");
        (dir, vault, database)
    }

    #[test]
    fn pooled_connections_apply_session_pragmas() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("index.db");
        let db = IndexDatabase::open(&db_path).expect("database opens");

        // Pin one connection so the pool must hand out others. Regression:
        // session pragmas ran only on the first pooled connection, so every
        // other connection kept SQLite's zero busy timeout and failed
        // immediately with SQLITE_BUSY under concurrent daemon/CLI access.
        let _pinned = db.connection().expect("pin first connection");
        // Hold every borrowed connection so each loop iteration draws a
        // genuinely distinct connection from the pool.
        let mut held = Vec::new();
        for _ in 0..4 {
            let conn = db.connection().expect("pooled connection");
            let busy_timeout: i64 = conn
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .expect("read busy_timeout");
            assert_eq!(
                busy_timeout, 5000,
                "every pooled connection must carry the configured busy timeout"
            );
            let foreign_keys: i64 = conn
                .pragma_query_value(None, "foreign_keys", |row| row.get(0))
                .expect("read foreign_keys");
            assert_eq!(foreign_keys, 1, "foreign key enforcement must be enabled");
            let journal_mode: String = conn
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .expect("read journal_mode");
            assert_eq!(journal_mode, "wal", "every connection must use the WAL");
            held.push(conn);
        }
    }

    #[test]
    fn remove_note_cascades_metadata_on_fresh_connections() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("index.db");
        let db = IndexDatabase::open(&db_path).expect("database opens");

        // Pin the first pooled connection so the rest of the test runs on
        // freshly created ones; CASCADE cleanup must work on all of them.
        let _pinned = db.connection().expect("pin first connection");

        let note = load_note("Photography Equipment");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("metadata extracts");
        let links = make_resolved_links(&extraction);
        db.upsert_note(&note, &extraction, &links, Utc::now())
            .expect("note upserts");

        assert!(db.remove_note(&note.id).expect("note removes"));

        let conn = db.connection().expect("verification connection");
        let queries = [
            (
                "metadata",
                "SELECT COUNT(*) FROM metadata WHERE note_id = ?1",
            ),
            (
                "metadata_dates",
                "SELECT COUNT(*) FROM metadata_dates WHERE note_id = ?1",
            ),
            (
                "note_links",
                "SELECT COUNT(*) FROM note_links WHERE source_id = ?1",
            ),
        ];
        for (table, sql) in queries {
            let count: i64 = conn
                .query_row(sql, [&note.id], |row| row.get(0))
                .expect("count query");
            assert_eq!(count, 0, "{table} rows must cascade when a note is removed");
        }
    }

    fn write_note(db: &IndexDatabase, id: &str) {
        let note = NoteRecord::new(
            id,
            format!("{id}.md"),
            Utc::now(),
            format!("text of {id}\n"),
        );
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("metadata extracts");
        db.upsert_note(&note, &extraction, &[], Utc::now())
            .expect("note upserts");
    }

    fn sorted_note_ids(db: &IndexDatabase) -> Vec<String> {
        let mut ids = db.list_note_ids().expect("list note ids");
        ids.sort();
        ids
    }

    fn stored_version(conn: &Connection) -> i32 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version")
    }

    /// The tables of a schema 6 index that version 7 must replace: `notes`
    /// without `content_fingerprint`, the FTS table, and a sqlite-vec table.
    fn write_schema_6_index(path: &Path) {
        ensure_sqlite_vec_registered().expect("sqlite-vec registers");
        let conn = Connection::open(path).expect("raw connection");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("enable WAL");
        conn.execute_batch(
            "CREATE TABLE notes (
                 id TEXT PRIMARY KEY,
                 title TEXT,
                 relative_path TEXT NOT NULL,
                 file_modified_at INTEGER NOT NULL,
                 indexed_at INTEGER NOT NULL,
                 created_at INTEGER
             );
             CREATE VIRTUAL TABLE notes_fts USING fts5(
                 id UNINDEXED, content, metadata, tokenize = 'porter unicode61', columnsize = 0
             );
             CREATE VIRTUAL TABLE note_embeddings USING vec0(
                 note_id TEXT, vector FLOAT[2] distance_metric=cosine, model TEXT, indexed_at INTEGER
             );
             INSERT INTO notes VALUES ('legacy', NULL, 'legacy.md', 0, 0, NULL);
             INSERT INTO notes_fts (id, content, metadata) VALUES ('legacy', 'legacy text', '');
             INSERT INTO note_embeddings (note_id, vector, model, indexed_at)
                 VALUES ('legacy', '[0.5, 0.5]', 'old-model', 0);
             PRAGMA user_version = 6;",
        )
        .expect("write schema 6 index");
    }

    #[test]
    fn client_cannot_rebuild_an_incompatible_vector_index() -> Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("index.db");
        write_schema_6_index(&path);
        let err = IndexDatabase::open_for_client(&path).unwrap_err();
        assert!(format!("{err:#}").contains("arrowhead index restart"));
        let conn = Connection::open(&path)?;
        assert_eq!(stored_version(&conn), 6);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM note_embeddings", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn upgrading_full_text_keys_preserves_vectors_and_handles_an_older_writer() -> Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("index.db");
        write_schema_6_index(&path);
        let old = Connection::open(&path)?;
        old.execute_batch(
            "ALTER TABLE notes ADD COLUMN content_fingerprint TEXT NOT NULL DEFAULT '';
             UPDATE notes_fts SET rowid = 41 WHERE id = 'legacy';",
        )?;
        apply_migrations(&old)?;
        old.pragma_update(None, "user_version", 7)?;
        let vector = || {
            old.query_row(
            "SELECT vector FROM note_embeddings WHERE note_id = 'legacy' AND model = 'old-model'",
            [], |row| row.get::<_,Vec<u8>>(0)
        )
        };
        let before = vector()?;
        let db = IndexDatabase::open_for_client(&path)?;
        assert_eq!(vector()?, before);
        let key: i64 = old.query_row(
            "SELECT fts_rowid FROM notes WHERE id = 'legacy'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(key, 41);
        write_note(&db, "other");
        old.execute_batch(
            "DELETE FROM notes_fts;
             INSERT INTO notes_fts (rowid, id, content, metadata) VALUES
                 (41, 'other', 'sibling', ''), (70, 'legacy', 'changed', '');
             VACUUM;",
        )?;
        let db = IndexDatabase::open(&path)?;
        assert_eq!(db.note_excerpt("legacy", 99)?.as_deref(), Some("changed"));
        write_note(&db, "legacy");
        assert!(db.matching_note_ids("changed")?.is_empty());
        assert!(db.matching_note_ids("text")?.contains("legacy"));
        assert!(db.remove_note("legacy")?);
        assert_eq!(db.note_excerpt("legacy", 99)?, None);
        assert_eq!(db.note_excerpt("other", 99)?.as_deref(), Some("sibling"));
        assert!(db.remove_note("other")?);
        assert_eq!(
            old.query_row("SELECT COUNT(*) FROM notes_fts", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn upgrade_rebuilds_the_database_other_connections_have_open() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("index.db");
        write_schema_6_index(&db_path);
        // Another process using the old index, such as a running daemon.
        let observer = Connection::open(&db_path).expect("observer connection");
        assert_eq!(stored_version(&observer), 6);

        let db = IndexDatabase::open(&db_path).expect("schema 6 index upgrades");
        write_note(&db, "fresh");

        assert_eq!(stored_version(&observer), INDEX_SCHEMA_VERSION);
        let mut stmt = observer
            .prepare("SELECT id FROM notes")
            .expect("observer reads notes");
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .expect("query notes")
            .collect::<rusqlite::Result<_>>()
            .expect("read notes");
        assert_eq!(
            ids,
            vec!["fresh".to_string()],
            "the upgrade must rebuild the database other connections hold, not a new file"
        );
    }

    #[test]
    fn open_waits_for_a_concurrent_initialiser_instead_of_replacing_its_database() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("index.db");
        // Another opener partway through creating the index holds the write
        // lock, with one table written and the version still 0.
        let initialiser = Connection::open(&db_path).expect("initialiser connection");
        initialiser
            .pragma_update(None, "journal_mode", "WAL")
            .expect("enable WAL");
        initialiser
            .execute_batch("BEGIN IMMEDIATE; CREATE TABLE notes (id TEXT PRIMARY KEY);")
            .expect("start initialising");

        let path = db_path.clone();
        let opener = thread::spawn(move || IndexDatabase::open(path));
        thread::sleep(Duration::from_millis(300));
        assert!(
            !opener.is_finished(),
            "open must wait for the initialiser's write lock"
        );

        // The initialiser fails; the waiting opener then creates the schema itself.
        initialiser.execute_batch("ROLLBACK").expect("roll back");
        let db = opener
            .join()
            .expect("opener thread")
            .expect("open succeeds once the lock is released");
        write_note(&db, "after");

        assert_eq!(stored_version(&initialiser), INDEX_SCHEMA_VERSION);
        let visible: i64 = initialiser
            .query_row("SELECT COUNT(*) FROM notes WHERE id = 'after'", [], |row| {
                row.get(0)
            })
            .expect("count notes");
        assert_eq!(
            visible, 1,
            "the initialiser's connection must see the opener's database"
        );
    }

    /// Open `path` from `openers` threads, each starting `stagger` after the
    /// previous one, and write one note through each handle.
    fn open_concurrently(path: &Path, openers: usize, stagger: Duration) -> Vec<IndexDatabase> {
        let barrier = Arc::new(Barrier::new(openers));
        let threads: Vec<_> = (0..openers)
            .map(|i| {
                let (path, barrier) = (path.to_path_buf(), Arc::clone(&barrier));
                thread::spawn(move || {
                    barrier.wait();
                    thread::sleep(stagger * i as u32);
                    let db = IndexDatabase::open(&path).expect("concurrent open succeeds");
                    write_note(&db, &format!("note-{i}"));
                    db
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|handle| handle.join().expect("opener thread"))
            .collect()
    }

    #[test]
    fn concurrent_first_opens_share_one_database() {
        // Simultaneous starts race to switch the new file to WAL. Staggered
        // starts make later openers arrive while an earlier one initialises it.
        for stagger in [Duration::ZERO, Duration::from_micros(250)] {
            let dir = TempDir::new().expect("tempdir");
            let db_path = dir.path().join(".arrowhead/index.db");
            let databases = open_concurrently(&db_path, 8, stagger);

            let expected: Vec<String> = (0..8).map(|i| format!("note-{i}")).collect();
            let reopened = IndexDatabase::open(&db_path).expect("reopen");
            for db in databases.iter().chain([&reopened]) {
                assert_eq!(
                    sorted_note_ids(db),
                    expected,
                    "every opener must write to and read from one database"
                );
            }
        }
    }

    #[test]
    fn concurrent_upgrades_rebuild_once_and_keep_every_later_write() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("index.db");
        write_schema_6_index(&db_path);
        let databases = open_concurrently(&db_path, 6, Duration::ZERO);

        let expected: Vec<String> = (0..6).map(|i| format!("note-{i}")).collect();
        let reopened = IndexDatabase::open(&db_path).expect("reopen");
        for db in databases.iter().chain([&reopened]) {
            assert_eq!(
                sorted_note_ids(db),
                expected,
                "no opener may rebuild over another opener's accepted write"
            );
        }
    }

    #[test]
    fn uncommitted_rebuild_leaves_the_previous_index_usable() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("index.db");
        write_schema_6_index(&db_path);
        let mut conn = Connection::open(&db_path).expect("raw connection");
        {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("lock database");
            assert!(drop_tables(&tx).expect("drop tables") > 0);
            apply_migrations(&tx).expect("create schema");
            // Dropped without COMMIT, as when the process dies mid-rebuild.
        }

        assert_eq!(stored_version(&conn), 6);
        for (sql, what) in [
            ("SELECT COUNT(*) FROM notes WHERE id = 'legacy'", "note row"),
            (
                "SELECT COUNT(*) FROM notes_fts WHERE notes_fts MATCH 'legacy'",
                "FTS match",
            ),
            (
                "SELECT COUNT(*) FROM note_embeddings WHERE note_id = 'legacy'",
                "vector row",
            ),
        ] {
            let count: i64 = conn
                .query_row(sql, [], |row| row.get(0))
                .unwrap_or_else(|err| panic!("{what} must still be readable: {err}"));
            assert_eq!(count, 1, "{what} must survive the aborted rebuild");
        }

        let db = IndexDatabase::open(&db_path).expect("the next open upgrades");
        assert!(sorted_note_ids(&db).is_empty());
    }

    #[test]
    fn newer_schema_is_refused_and_left_untouched() {
        for journal_mode in ["wal", "delete"] {
            let dir = TempDir::new().expect("tempdir");
            let db_path = dir.path().join("index.db");
            write_schema_6_index(&db_path);
            let newer = INDEX_SCHEMA_VERSION + 1;
            let conn = Connection::open(&db_path).expect("raw connection");
            conn.pragma_update(None, "journal_mode", journal_mode)
                .expect("set journal mode");
            conn.pragma_update(None, "user_version", newer)
                .expect("set newer version");

            IndexDatabase::open(&db_path)
                .expect_err("an older build must not rebuild a newer index");

            assert_eq!(stored_version(&conn), newer);
            let mode: String = conn
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .expect("read journal mode");
            assert_eq!(mode, journal_mode, "refusal must not change journal mode");
            let kept: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM notes WHERE id = 'legacy'",
                    [],
                    |row| row.get(0),
                )
                .expect("count notes");
            assert_eq!(kept, 1, "the newer index must keep its rows");
        }
    }

    #[test]
    fn schema_mismatch_rebuild_handles_stale_wal_companions() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("index.db");
        // A raw connection closes synchronously, before its sidecar files are
        // truncated. A pool can still have connections closing on worker threads.
        {
            let conn = Connection::open(&db_path).expect("raw connection");
            conn.pragma_update(None, "journal_mode", "WAL")
                .expect("enable WAL");
            conn.execute_batch("CREATE TABLE legacy (id TEXT); PRAGMA user_version = 1;")
                .expect("create old schema");
        }
        fs::write(dir.path().join("index.db-wal"), b"").expect("plant wal");
        fs::write(dir.path().join("index.db-shm"), b"").expect("plant shm");

        let db = IndexDatabase::open(&db_path).expect("database rebuilds");
        let conn = db.connection().expect("connection");
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read version");
        assert_eq!(version, INDEX_SCHEMA_VERSION);
    }

    #[test]
    fn creates_schema_on_open() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("index.db");
        let db = IndexDatabase::open(&db_path).expect("database opens");

        let conn = db.connection().expect("connection available");
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")
            .expect("query tables");
        let tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .expect("iterate tables")
            .filter_map(Result::ok)
            .collect();

        assert!(tables.iter().any(|name| name == "notes"));
        assert!(tables.iter().any(|name| name == "metadata"));
        assert!(tables.iter().any(|name| name == "notes_fts"));
        assert!(tables.iter().any(|name| name == "metric_files"));
        assert!(tables.iter().any(|name| name == "metric_records"));
        assert!(tables.iter().any(|name| name == "metric_issues"));
        assert!(tables.iter().any(|name| name == "metric_links"));
    }

    #[tokio::test]
    async fn resolve_note_reference_matches_titles_and_aliases_case_insensitively() {
        let (_dir, vault, database) = temp_vault_with_indexed_notes(&[
            (
                "P0471 Weight Loss.md",
                "---\naliases:\n  - P0471 Weight Tracker\n---\n\n# Weight loss\n",
            ),
            ("Other Note.md", "# Other\n"),
        ]);
        let indexer = Indexer::new(
            Arc::clone(&vault),
            Arc::new(database.clone()),
            IndexerConfig::default(),
            None,
        );
        indexer.index_all().await.expect("index succeeds");

        let title_match = database
            .resolve_note_reference("P0471 Weight loss")
            .expect("title lookup succeeds")
            .expect("title match");
        assert_eq!(title_match.note_id, "P0471 Weight Loss");
        assert!(matches!(
            title_match.kind,
            NoteReferenceMatchKind::NormalizedId | NoteReferenceMatchKind::Title
        ));

        let alias_match = database
            .resolve_note_reference("p0471 weight tracker")
            .expect("alias lookup succeeds")
            .expect("alias match");
        assert_eq!(alias_match.note_id, "P0471 Weight Loss");
        assert_eq!(alias_match.kind, NoteReferenceMatchKind::Alias);
    }

    #[test]
    fn upsert_metrics_file_persists_records_and_issues() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let relative_path = "Metrics/withings.metrics.ndjson";
        let rows = parse_metric_rows(
            concat!(
                r#"{"id":"01AAA","ts":"2026-04-14T08:30:00+00:00","date":"2026-04-14","key":"body.weight","value":105.6,"unit":"kg","source":"withings","origin_id":"withings:1","note":"Morning weigh-in","context":{"device":"scale"},"tags":["health","weight"]}"#,
                "\n",
                r#"{"id":"01AAB","ts":"2026-04-14T09:00:00+00:00","key":"body.weight","value":105.2,"unit":"kg","source":"withings","extra":"kept"}"#,
                "\n",
                r##"{"id":"01AAC","ts":"2026-04-14T10:00:00+00:00","value":104.9,"source":"withings"}"##
            ),
            relative_path,
        );
        let file_modified_at = Utc::now();
        let indexed_at = Utc::now();

        db.upsert_metrics_file(relative_path, file_modified_at, &rows, indexed_at)
            .expect("upsert succeeds");

        let conn = db.connection().expect("connection");
        let file_row: (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT row_count, record_count, warning_count, error_count
                 FROM metric_files WHERE relative_path = ?1",
                [relative_path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("fetch metric file row");
        assert_eq!(file_row, (3, 2, 1, 1));

        let record_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM metric_records", [], |row| row.get(0))
            .expect("count metric records");
        assert_eq!(record_count, 2);

        let first_record: (String, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT validation_status, tags_json, context_json, extra_fields_json
                 FROM metric_records
                 WHERE source_file = ?1 AND source_line = 1",
                [relative_path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("fetch first metric record");
        assert_eq!(first_record.0, "valid");
        assert_eq!(first_record.1.as_deref(), Some(r#"["health","weight"]"#));
        assert_eq!(first_record.2.as_deref(), Some(r#"{"device":"scale"}"#));
        assert!(first_record.3.is_none());

        let second_record: (String, Option<String>) = conn
            .query_row(
                "SELECT validation_status, extra_fields_json
                 FROM metric_records
                 WHERE source_file = ?1 AND source_line = 2",
                [relative_path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("fetch second metric record");
        assert_eq!(second_record.0, "warning");
        assert_eq!(second_record.1.as_deref(), Some(r#"{"extra":"kept"}"#));

        let issues: Vec<(i64, String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT source_line, severity, code
                     FROM metric_issues
                     WHERE source_file = ?1
                     ORDER BY source_line, issue_ordinal",
                )
                .expect("prepare metric issue query");
            let rows = stmt
                .query_map([relative_path], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .expect("iterate metric issues");
            rows.map(|row| row.expect("issue row")).collect()
        };
        assert_eq!(
            issues,
            vec![
                (2, "warning".to_string(), "unknown_field".to_string()),
                (3, "error".to_string(), "invalid_key".to_string()),
            ]
        );

        let state = db
            .metric_file_state(relative_path)
            .expect("metric file state query")
            .expect("metric file state present");
        assert_eq!(
            state.file_modified_at.timestamp_micros(),
            file_modified_at.timestamp_micros()
        );
        assert_eq!(
            state.indexed_at.timestamp_micros(),
            indexed_at.timestamp_micros()
        );
    }

    #[test]
    fn upsert_metrics_file_replaces_existing_rows() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let relative_path = "Metrics/withings.metrics.ndjson";
        let initial_rows = parse_metric_rows(
            r#"{"id":"01AAA","ts":"2026-04-14T08:30:00+00:00","key":"body.weight","value":105.6,"unit":"kg","source":"withings","extra":"kept"}"#,
            relative_path,
        );
        db.upsert_metrics_file(relative_path, Utc::now(), &initial_rows, Utc::now())
            .expect("first upsert succeeds");

        let replacement_rows = parse_metric_rows(
            r#"{"id":"01BBB","ts":"2026-04-15T08:30:00+00:00","key":"body.weight","value":104.4,"unit":"kg","source":"withings"}"#,
            relative_path,
        );
        db.upsert_metrics_file(relative_path, Utc::now(), &replacement_rows, Utc::now())
            .expect("second upsert succeeds");

        let conn = db.connection().expect("connection");
        let ids: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id FROM metric_records
                     WHERE source_file = ?1
                     ORDER BY source_line",
                )
                .expect("prepare metric record query");
            let rows = stmt
                .query_map([relative_path], |row| row.get(0))
                .expect("iterate metric record ids");
            rows.map(|row| row.expect("metric record id")).collect()
        };
        assert_eq!(ids, vec!["01BBB".to_string()]);

        let issue_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM metric_issues WHERE source_file = ?1",
                [relative_path],
                |row| row.get(0),
            )
            .expect("count metric issues");
        assert_eq!(issue_count, 0);

        let counts: (i64, i64, i64) = conn
            .query_row(
                "SELECT row_count, record_count, warning_count
                 FROM metric_files WHERE relative_path = ?1",
                [relative_path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("fetch metric file counts");
        assert_eq!(counts, (1, 1, 0));
    }

    #[test]
    fn upsert_metrics_file_skips_invalid_duplicate_records() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let relative_path = "Metrics/withings.metrics.ndjson";
        let rows = parse_metric_rows(
            concat!(
                r#"{"id":"01AAA","ts":"2026-04-14T08:30:00+00:00","key":"body.weight","value":105.6,"unit":"kg","source":"withings"}"#,
                "\n",
                r#"{"id":"01AAA","ts":"2026-04-14T09:00:00+00:00","key":"body.weight","value":105.1,"unit":"kg","source":"withings"}"#
            ),
            relative_path,
        );

        db.upsert_metrics_file(relative_path, Utc::now(), &rows, Utc::now())
            .expect("upsert succeeds");

        let conn = db.connection().expect("connection");
        let counts: (i64, i64, i64) = conn
            .query_row(
                "SELECT row_count, record_count, error_count
                 FROM metric_files WHERE relative_path = ?1",
                [relative_path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("fetch metric file counts");
        assert_eq!(counts, (2, 0, 2));

        let record_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM metric_records WHERE source_file = ?1",
                [relative_path],
                |row| row.get(0),
            )
            .expect("count metric records");
        assert_eq!(record_count, 0);
    }

    #[test]
    fn metric_file_states_returns_all_records() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");

        for (relative_path, record_id) in [
            ("Metrics/withings.metrics.ndjson", "01AAA"),
            ("Metrics/whoop.metrics.ndjson", "01AAB"),
        ] {
            let rows = parse_metric_rows(
                &format!(
                    r#"{{"id":"{record_id}","ts":"2026-04-14T08:30:00+00:00","key":"body.weight","value":105.6,"unit":"kg","source":"withings"}}"#
                ),
                relative_path,
            );
            db.upsert_metrics_file(relative_path, Utc::now(), &rows, Utc::now())
                .expect("upsert succeeds");
        }

        let states = db.metric_file_states().expect("metric file states query");
        assert_eq!(states.len(), 2);
        assert!(states.contains_key("Metrics/withings.metrics.ndjson"));
        assert!(states.contains_key("Metrics/whoop.metrics.ndjson"));
    }

    #[test]
    fn remove_metrics_file_cleans_up_rows() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let relative_path = "Metrics/withings.metrics.ndjson";
        let rows = parse_metric_rows(
            r#"{"id":"01AAA","ts":"2026-04-14T08:30:00+00:00","key":"body.weight","value":105.6,"unit":"kg","source":"withings","extra":"kept"}"#,
            relative_path,
        );
        db.upsert_metrics_file(relative_path, Utc::now(), &rows, Utc::now())
            .expect("upsert succeeds");

        assert!(
            db.remove_metrics_file(relative_path)
                .expect("remove metrics file")
        );
        assert!(
            !db.remove_metrics_file(relative_path)
                .expect("second remove returns false")
        );

        let conn = db.connection().expect("connection");
        let file_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM metric_files", [], |row| row.get(0))
            .expect("count metric files");
        let record_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM metric_records", [], |row| row.get(0))
            .expect("count metric records");
        let issue_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM metric_issues", [], |row| row.get(0))
            .expect("count metric issues");
        assert_eq!((file_count, record_count, issue_count), (0, 0, 0));
    }

    #[test]
    fn upsert_note_persists_content_and_metadata() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let note = load_note("Photography Equipment");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("extract succeeds");

        let resolved_links = make_resolved_links(&extraction);

        db.upsert_note(&note, &extraction, &resolved_links, Utc::now())
            .expect("upsert succeeds");

        let conn = db.connection().expect("connection");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM notes WHERE id = ?1",
                [&note.id],
                |row| row.get(0),
            )
            .expect("count notes");
        assert_eq!(count, 1);

        let category: String = conn
            .query_row(
                "SELECT value FROM metadata WHERE note_id = ?1 AND key = 'category'",
                [&note.id],
                |row| row.get(0),
            )
            .expect("fetch metadata");
        assert_eq!(category, "\"reference\"");

        let fts_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM notes_fts WHERE id = ?1",
                [&note.id],
                |row| row.get(0),
            )
            .expect("count fts row");
        assert_eq!(fts_count, 1);

        let link_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM note_links WHERE source_id = ?1 AND target_id IS NOT NULL",
                [&note.id],
                |row| row.get(0),
            )
            .expect("count links");
        assert!(link_count >= 1);
    }

    #[test]
    fn metadata_date_rows_are_recorded() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let note = load_note("Complex Metadata Types");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("extract succeeds");
        let resolved_links = make_resolved_links(&extraction);

        db.upsert_note(&note, &extraction, &resolved_links, Utc::now())
            .expect("upsert succeeds");

        let conn = db.connection().expect("connection");
        let mut stmt = conn
            .prepare("SELECT value FROM metadata_dates WHERE note_id = ?1 AND key = 'date'")
            .expect("prepare metadata date query");
        let rows = stmt
            .query_map([&note.id], |row| row.get::<_, i64>(0))
            .expect("iterate metadata dates");

        let mut values = Vec::new();
        for row in rows {
            values.push(row.expect("row value"));
        }

        let expected = parse_absolute_date("2024-01-20")
            .expect("parse frontmatter date")
            .instant
            .timestamp_micros();
        assert!(values.contains(&expected));
    }

    #[test]
    fn filter_note_ids_respects_metadata_dates() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let note = load_note("Complex Metadata Types");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("extract succeeds");
        let resolved_links = make_resolved_links(&extraction);

        db.upsert_note(&note, &extraction, &resolved_links, Utc::now())
            .expect("upsert succeeds");

        let matching_filters =
            crate::query::parse_query("metadata AND date:2024-01-01..2024-01-31")
                .expect("parse filters")
                .filters;
        let allowed = db
            .filter_note_ids(&[note.id.clone()], &matching_filters)
            .expect("filter applies");
        assert!(allowed.contains(&note.id));

        let non_matching_filters =
            crate::query::parse_query("metadata AND date:2023-01-01..2023-12-31")
                .expect("parse filters")
                .filters;
        let rejected = db
            .filter_note_ids(&[note.id.clone()], &non_matching_filters)
            .expect("filter applies");
        assert!(!rejected.contains(&note.id));
    }

    #[test]
    fn note_state_reports_indexed_timestamps() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let note = load_note("2024-01-15");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("extract succeeds");

        let indexed_at = Utc::now();
        let resolved_links = make_resolved_links(&extraction);

        db.upsert_note(&note, &extraction, &resolved_links, indexed_at)
            .expect("upsert succeeds");

        let state = db
            .note_state(&note.id)
            .expect("state query succeeds")
            .expect("state present");

        assert_eq!(
            state.file_modified_at.timestamp_micros(),
            note.file_modified_at.timestamp_micros()
        );
        assert_eq!(
            state.indexed_at.timestamp_micros(),
            indexed_at.timestamp_micros()
        );
    }

    #[test]
    fn note_states_returns_all_records() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");

        for note_id in ["2024-01-15", "Photography Equipment"] {
            let note = load_note(note_id);
            let extraction = MetadataExtractor::new()
                .extract(&note)
                .expect("extract succeeds");
            let resolved_links = make_resolved_links(&extraction);
            db.upsert_note(&note, &extraction, &resolved_links, Utc::now())
                .expect("upsert succeeds");
        }

        let states = db.note_states().expect("note states query");
        assert_eq!(states.len(), 2);
        assert!(states.contains_key("2024-01-15"));
        assert!(states.contains_key("Photography Equipment"));
    }

    #[test]
    fn connection_for_thread_reuses_same_handle() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");

        {
            let conn = db.connection_for_thread().expect("thread connection");
            conn.execute("CREATE TEMP TABLE temp_conn_test (id INTEGER)", [])
                .expect("create temp table");
        }

        let conn = db.connection_for_thread().expect("thread connection reuse");
        let temp_table_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_temp_master WHERE name = 'temp_conn_test'",
                [],
                |row| row.get(0),
            )
            .expect("inspect temp tables");

        assert_eq!(temp_table_count, 1);
    }

    #[test]
    fn metadata_for_notes_returns_expected_fields() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let note = load_note("Photography Equipment");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("extract succeeds");
        let resolved_links = make_resolved_links(&extraction);
        db.upsert_note(&note, &extraction, &resolved_links, Utc::now())
            .expect("upsert succeeds");

        let metadata = db
            .metadata_for_notes(&[note.id.clone()])
            .expect("metadata query succeeds");
        let map = metadata.get(&note.id).expect("metadata present");
        assert_eq!(
            map.get("category").and_then(|value| value.as_str()),
            Some("reference")
        );
        assert!(map.get("tags").is_some());
    }

    #[test]
    fn list_note_ids_returns_inserted_notes() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let note = load_note("Photography Equipment");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("extract succeeds");
        db.upsert_note(&note, &extraction, &[], Utc::now())
            .expect("upsert succeeds");

        let ids = db.list_note_ids().expect("list note ids");
        assert_eq!(ids, vec![note.id.clone()]);
    }

    #[test]
    fn remove_note_cleans_up_row_and_fts() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let note = load_note("Photography Equipment");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("extract succeeds");
        db.upsert_note(&note, &extraction, &[], Utc::now())
            .expect("upsert succeeds");

        assert!(db.remove_note(&note.id).expect("remove note"));
        assert!(
            !db.remove_note(&note.id)
                .expect("second removal returns false")
        );

        let ids = db.list_note_ids().expect("list note ids");
        assert!(ids.is_empty());

        let conn = db.connection().expect("connection");
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM notes_fts WHERE id = ?1",
                [&note.id],
                |row| row.get(0),
            )
            .expect("query fts table");
        assert_eq!(remaining, 0);
    }

    #[test]
    fn search_fts_returns_ranked_results() {
        let dir = TempDir::new().expect("tempdir");
        let db = IndexDatabase::open(dir.path().join("index.db")).expect("database opens");
        let note = load_note("Photography Equipment");
        let extraction = MetadataExtractor::new()
            .extract(&note)
            .expect("extract succeeds");
        let resolved_links = make_resolved_links(&extraction);
        db.upsert_note(&note, &extraction, &resolved_links, Utc::now())
            .expect("upsert succeeds");

        let matches = db
            .search_fts("metadata:\"category:reference\"", 5)
            .expect("fts search succeeds");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].note_id, note.id);
        assert!(matches[0].rank.is_finite());
        assert!(matches[0].snippet.is_some());
    }
}
