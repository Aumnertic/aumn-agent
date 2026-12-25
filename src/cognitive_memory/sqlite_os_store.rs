//! Durable SQLite Backing Store for the MemGPT-style Virtual Context Memory OS
//! (`cm_core_blocks`, `cm_core_edit_journal`, `cm_sessions`, `cm_recall_entries`,
//! `cm_virtual_pages`, `cm_summary_nodes`, and atomic `cm_os_checkpoints`).

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::core_blocks::{BlockRole, CoreMemoryBank, CoreMemoryBlock};
use super::edit_journal::{CoreEditJournal, CoreEditKind, CoreEditRecord};
use super::page_table::{PageResidency, VirtualPage, VirtualPageTable};
use super::recall_log::{
    RecallEntry, RecallMemoryLog, RecallRole, ResidencyStatus, SessionMetadata, ToolTracePayload,
};
use super::summarizer::{HierarchicalSummaryBuffer, SummaryLevel, SummaryNode};
use super::types::{
    CognitiveMemoryConfig, CognitiveMemoryError, ContentDigest, MemoryBlockId, MetadataMap, PageId,
    RecallEntryId, Revision, SessionId, SummaryNodeId, TimeWindow, current_epoch_ms,
};

const OS_SCHEMA_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS cm_core_blocks (
    block_id        TEXT PRIMARY KEY,
    role_json       TEXT NOT NULL,
    description     TEXT NOT NULL,
    value           TEXT NOT NULL,
    char_count      INTEGER NOT NULL,
    token_count     INTEGER NOT NULL,
    char_limit      INTEGER NOT NULL,
    token_limit     INTEGER NOT NULL,
    read_only       INTEGER NOT NULL,
    render_priority INTEGER NOT NULL,
    revision        INTEGER NOT NULL,
    content_digest  TEXT NOT NULL,
    created_at_ms   INTEGER NOT NULL,
    updated_at_ms   INTEGER NOT NULL,
    metadata_json   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS cm_core_edit_journal (
    sequence        INTEGER PRIMARY KEY,
    block_id        TEXT NOT NULL,
    prev_revision   INTEGER NOT NULL,
    new_revision    INTEGER NOT NULL,
    kind_json       TEXT NOT NULL,
    previous_value  TEXT NOT NULL,
    new_value       TEXT NOT NULL,
    unified_diff    TEXT NOT NULL,
    rationale       TEXT,
    timestamp_ms    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cm_edit_block ON cm_core_edit_journal(block_id, sequence);

CREATE TABLE IF NOT EXISTS cm_sessions (
    session_id      TEXT PRIMARY KEY,
    title           TEXT NOT NULL,
    started_at_ms   INTEGER NOT NULL,
    last_active_ms  INTEGER NOT NULL,
    closed_at_ms    INTEGER,
    entry_count     INTEGER NOT NULL,
    total_tokens    INTEGER NOT NULL,
    metadata_json   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS cm_recall_entries (
    sequence            INTEGER PRIMARY KEY,
    entry_id            TEXT NOT NULL UNIQUE,
    session_id          TEXT NOT NULL,
    turn_index          INTEGER NOT NULL,
    timestamp_ms        INTEGER NOT NULL,
    role                TEXT NOT NULL,
    content             TEXT NOT NULL,
    tool_trace_json     TEXT,
    token_count         INTEGER NOT NULL,
    importance          REAL NOT NULL,
    residency           TEXT NOT NULL,
    parent_summary_id   TEXT,
    content_digest      TEXT NOT NULL,
    tags_json           TEXT NOT NULL,
    metadata_json       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cm_recall_session ON cm_recall_entries(session_id, sequence);
CREATE INDEX IF NOT EXISTS idx_cm_recall_time ON cm_recall_entries(timestamp_ms, sequence);
CREATE INDEX IF NOT EXISTS idx_cm_recall_residency ON cm_recall_entries(residency, sequence);

CREATE TABLE IF NOT EXISTS cm_virtual_pages (
    page_id             TEXT PRIMARY KEY,
    session_id          TEXT NOT NULL,
    page_number         INTEGER NOT NULL,
    entry_ids_json      TEXT NOT NULL,
    min_sequence        INTEGER NOT NULL,
    max_sequence        INTEGER NOT NULL,
    min_timestamp_ms    INTEGER NOT NULL,
    max_timestamp_ms    INTEGER NOT NULL,
    token_count         INTEGER NOT NULL,
    max_importance      REAL NOT NULL,
    mean_importance     REAL NOT NULL,
    residency           TEXT NOT NULL,
    created_tick        INTEGER NOT NULL,
    last_access_tick    INTEGER NOT NULL,
    last_evicted_tick   INTEGER,
    access_count        INTEGER NOT NULL,
    fault_in_count      INTEGER NOT NULL,
    reference_bit       INTEGER NOT NULL,
    summary_node_id     TEXT,
    updated_at_ms       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cm_pages_session ON cm_virtual_pages(session_id, page_number);

CREATE TABLE IF NOT EXISTS cm_summary_nodes (
    summary_id          TEXT PRIMARY KEY,
    session_id          TEXT,
    level               INTEGER NOT NULL,
    summary_text        TEXT NOT NULL,
    token_count         INTEGER NOT NULL,
    keywords_json       TEXT NOT NULL,
    tool_outcomes_json  TEXT NOT NULL,
    source_pages_json   TEXT NOT NULL,
    source_entries_json TEXT NOT NULL,
    child_ids_json      TEXT NOT NULL,
    superseded_by       TEXT,
    active_in_buffer    INTEGER NOT NULL,
    window_start_ms     INTEGER,
    window_end_ms       INTEGER,
    content_digest      TEXT NOT NULL,
    created_at_ms       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS cm_os_checkpoints (
    checkpoint_id   TEXT PRIMARY KEY,
    label           TEXT NOT NULL,
    config_json     TEXT NOT NULL,
    block_count     INTEGER NOT NULL,
    recall_count    INTEGER NOT NULL,
    page_count      INTEGER NOT NULL,
    summary_count   INTEGER NOT NULL,
    created_at_ms   INTEGER NOT NULL
);
"#;

/// Metadata record describing an atomic OS checkpoint persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsCheckpointMeta {
    pub checkpoint_id: String,
    pub label: String,
    pub block_count: usize,
    pub recall_count: usize,
    pub page_count: usize,
    pub summary_count: usize,
    pub created_at_ms: i64,
}

/// Durable SQLite persistence manager for the Virtual Context Memory OS.
pub struct SqliteOsStore {
    conn: Connection,
}

impl SqliteOsStore {
    /// Opens an in-memory SQLite database initialized with all Virtual Context OS tables.
    pub fn open_in_memory() -> Result<Self, CognitiveMemoryError> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.initialize_schema()?;
        Ok(store)
    }

    /// Opens or creates a WAL-enabled file-backed SQLite database at `path`.
    pub fn open_path(path: impl AsRef<Path>) -> Result<Self, CognitiveMemoryError> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self { conn };
        store.initialize_schema()?;
        Ok(store)
    }

    /// Wraps an existing `rusqlite::Connection` and ensures OS memory tables exist.
    pub fn from_connection(conn: Connection) -> Result<Self, CognitiveMemoryError> {
        let store = Self { conn };
        store.initialize_schema()?;
        Ok(store)
    }

    /// Exposes a shared reference to the underlying `rusqlite::Connection` (used by stacked KG/Vector layers).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Exposes a mutable reference to the underlying `rusqlite::Connection`.
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    fn initialize_schema(&self) -> Result<(), CognitiveMemoryError> {
        self.conn.execute_batch(OS_SCHEMA_DDL)?;
        Ok(())
    }

    /// Upserts a single `CoreMemoryBlock` row.
    pub fn upsert_core_block(&self, block: &CoreMemoryBlock) -> Result<(), CognitiveMemoryError> {
        let role_json = serde_json::to_string(&block.role)?;
        let metadata_json = serde_json::to_string(&block.metadata)?;
        self.conn.execute(
            r#"
            INSERT INTO cm_core_blocks (
                block_id, role_json, description, value, char_count, token_count,
                char_limit, token_limit, read_only, render_priority, revision,
                content_digest, created_at_ms, updated_at_ms, metadata_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            ON CONFLICT(block_id) DO UPDATE SET
                role_json = excluded.role_json,
                description = excluded.description,
                value = excluded.value,
                char_count = excluded.char_count,
                token_count = excluded.token_count,
                char_limit = excluded.char_limit,
                token_limit = excluded.token_limit,
                read_only = excluded.read_only,
                render_priority = excluded.render_priority,
                revision = excluded.revision,
                content_digest = excluded.content_digest,
                updated_at_ms = excluded.updated_at_ms,
                metadata_json = excluded.metadata_json
            "#,
            params![
                block.id.as_str(),
                role_json,
                block.description,
                block.value,
                block.char_count as i64,
                block.token_count as i64,
                block.char_limit as i64,
                block.token_limit as i64,
                i32::from(block.read_only),
                block.render_priority,
                block.revision.value() as i64,
                block.content_digest.as_hex(),
                block.created_at_ms,
                block.updated_at_ms,
                metadata_json,
            ],
        )?;
        Ok(())
    }

    /// Loads all persisted `CoreMemoryBlock` records.
    pub fn load_core_blocks(&self) -> Result<Vec<CoreMemoryBlock>, CognitiveMemoryError> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT block_id, role_json, description, value, char_count, token_count,
                   char_limit, token_limit, read_only, render_priority, revision,
                   content_digest, created_at_ms, updated_at_ms, metadata_json
            FROM cm_core_blocks
            ORDER BY render_priority DESC, block_id ASC
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            let block_id_raw: String = row.get(0)?;
            let role_json: String = row.get(1)?;
            let description: String = row.get(2)?;
            let value: String = row.get(3)?;
            let char_count: i64 = row.get(4)?;
            let token_count: i64 = row.get(5)?;
            let char_limit: i64 = row.get(6)?;
            let token_limit: i64 = row.get(7)?;
            let read_only: i32 = row.get(8)?;
            let render_priority: i32 = row.get(9)?;
            let revision: i64 = row.get(10)?;
            let digest_hex: String = row.get(11)?;
            let created_at_ms: i64 = row.get(12)?;
            let updated_at_ms: i64 = row.get(13)?;
            let metadata_json: String = row.get(14)?;
            Ok((
                block_id_raw,
                role_json,
                description,
                value,
                char_count,
                token_count,
                char_limit,
                token_limit,
                read_only != 0,
                render_priority,
                revision,
                digest_hex,
                created_at_ms,
                updated_at_ms,
                metadata_json,
            ))
        })?;

        let mut blocks = Vec::new();
        for item in rows {
            let (
                id_raw,
                role_json,
                description,
                value,
                char_count,
                token_count,
                char_limit,
                token_limit,
                read_only,
                render_priority,
                revision,
                digest_hex,
                created_at_ms,
                updated_at_ms,
                metadata_json,
            ) = item?;
            let role: BlockRole = serde_json::from_str(&role_json)?;
            let metadata: MetadataMap = serde_json::from_str(&metadata_json)?;
            blocks.push(CoreMemoryBlock {
                id: MemoryBlockId(id_raw),
                role,
                description,
                value,
                char_count: char_count.max(0) as usize,
                token_count: token_count.max(0) as usize,
                char_limit: char_limit.max(0) as usize,
                token_limit: token_limit.max(0) as usize,
                read_only,
                render_priority,
                revision: Revision(revision.max(1) as u64),
                content_digest: ContentDigest::from_hex_unchecked(digest_hex),
                created_at_ms,
                updated_at_ms,
                metadata,
            });
        }
        Ok(blocks)
    }

    /// Persists a `CoreEditRecord` into `cm_core_edit_journal`.
    pub fn upsert_edit_record(&self, rec: &CoreEditRecord) -> Result<(), CognitiveMemoryError> {
        let kind_json = serde_json::to_string(&rec.kind)?;
        self.conn.execute(
            r#"
            INSERT OR REPLACE INTO cm_core_edit_journal (
                sequence, block_id, prev_revision, new_revision, kind_json,
                previous_value, new_value, unified_diff, rationale, timestamp_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            "#,
            params![
                rec.sequence as i64,
                rec.block_id.as_str(),
                rec.previous_revision.value() as i64,
                rec.new_revision.value() as i64,
                kind_json,
                rec.previous_value,
                rec.new_value,
                rec.unified_diff,
                rec.rationale,
                rec.timestamp_ms,
            ],
        )?;
        Ok(())
    }

    /// Loads all `CoreEditRecord` rows ordered by `sequence`.
    pub fn load_edit_records(&self) -> Result<Vec<CoreEditRecord>, CognitiveMemoryError> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT sequence, block_id, prev_revision, new_revision, kind_json,
                   previous_value, new_value, unified_diff, rationale, timestamp_ms
            FROM cm_core_edit_journal
            ORDER BY sequence ASC
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, i64>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (seq, bid, prev_r, new_r, kind_json, prev_v, new_v, diff, rationale, ts) = item?;
            let kind: CoreEditKind = serde_json::from_str(&kind_json)?;
            out.push(CoreEditRecord {
                sequence: seq.max(1) as u64,
                block_id: MemoryBlockId(bid),
                previous_revision: Revision(prev_r.max(0) as u64),
                new_revision: Revision(new_r.max(1) as u64),
                kind,
                previous_value: prev_v,
                new_value: new_v,
                unified_diff: diff,
                rationale,
                timestamp_ms: ts,
            });
        }
        Ok(out)
    }

    /// Upserts a `RecallEntry` into `cm_recall_entries`.
    pub fn upsert_recall_entry(&self, entry: &RecallEntry) -> Result<(), CognitiveMemoryError> {
        let tool_json = entry
            .tool_trace
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let tags_json = serde_json::to_string(&entry.tags)?;
        let metadata_json = serde_json::to_string(&entry.metadata)?;
        let parent_sum = entry.parent_summary_id.as_ref().map(|s| s.as_str());

        self.conn.execute(
            r#"
            INSERT INTO cm_recall_entries (
                sequence, entry_id, session_id, turn_index, timestamp_ms, role, content,
                tool_trace_json, token_count, importance, residency, parent_summary_id,
                content_digest, tags_json, metadata_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            ON CONFLICT(sequence) DO UPDATE SET
                residency = excluded.residency,
                parent_summary_id = excluded.parent_summary_id,
                importance = excluded.importance,
                tags_json = excluded.tags_json,
                metadata_json = excluded.metadata_json
            "#,
            params![
                entry.sequence as i64,
                entry.id.as_str(),
                entry.session_id.as_str(),
                entry.turn_index,
                entry.timestamp_ms,
                entry.role.as_str(),
                entry.content,
                tool_json,
                entry.token_count as i64,
                entry.importance,
                entry.residency.as_str(),
                parent_sum,
                entry.content_digest.as_hex(),
                tags_json,
                metadata_json,
            ],
        )?;
        Ok(())
    }

    /// Queries Recall entries directly via SQLite temporal & session index pushdown.
    pub fn query_recall_entries_sql(
        &self,
        window: TimeWindow,
        session_id: Option<&SessionId>,
        limit: usize,
    ) -> Result<Vec<RecallEntry>, CognitiveMemoryError> {
        let lower = window.start_ms.unwrap_or(i64::MIN);
        let upper = window.end_ms.unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            r#"
            SELECT sequence, entry_id, session_id, turn_index, timestamp_ms, role, content,
                   tool_trace_json, token_count, importance, residency, parent_summary_id,
                   content_digest, tags_json, metadata_json
            FROM cm_recall_entries
            WHERE timestamp_ms >= ?1 AND timestamp_ms <= ?2
              AND (?3 IS NULL OR session_id = ?3)
            ORDER BY sequence ASC
            LIMIT ?4
            "#,
        )?;
        let sess_param = session_id.map(|s| s.as_str());
        let rows = stmt.query_map(
            params![lower, upper, sess_param, limit.max(1) as i64],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, u32>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, f64>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, String>(14)?,
                ))
            },
        )?;

        let mut entries = Vec::new();
        for item in rows {
            let (
                seq,
                eid,
                sid,
                turn_idx,
                ts,
                role_tag,
                content,
                tool_json,
                tok_cnt,
                imp,
                res_tag,
                parent_sum,
                digest_hex,
                tags_json,
                meta_json,
            ) = item?;
            let tool_trace: Option<ToolTracePayload> =
                tool_json.as_deref().map(serde_json::from_str).transpose()?;
            let tags: Vec<String> = serde_json::from_str(&tags_json)?;
            let metadata: MetadataMap = serde_json::from_str(&meta_json)?;
            entries.push(RecallEntry {
                sequence: seq.max(1) as u64,
                id: RecallEntryId::from_raw(eid),
                session_id: SessionId(sid),
                turn_index: turn_idx,
                timestamp_ms: ts,
                role: RecallRole::from_tag(&role_tag),
                content,
                tool_trace,
                token_count: tok_cnt.max(0) as usize,
                importance: imp,
                residency: ResidencyStatus::from_tag(&res_tag),
                parent_summary_id: parent_sum.map(SummaryNodeId::from_raw),
                content_digest: ContentDigest::from_hex_unchecked(digest_hex),
                tags,
                metadata,
            });
        }
        Ok(entries)
    }

    /// Atomically checkpoints the full Virtual Context Memory OS state inside a single SQLite
    /// `IMMEDIATE` transaction and records an `OsCheckpointMeta` row.
    #[allow(clippy::too_many_arguments)]
    pub fn save_full_checkpoint(
        &mut self,
        checkpoint_id: &str,
        label: &str,
        config: &CognitiveMemoryConfig,
        core_bank: &CoreMemoryBank,
        journal: &CoreEditJournal,
        recall_log: &RecallMemoryLog,
        page_table: &VirtualPageTable,
        summary_buffer: &HierarchicalSummaryBuffer,
    ) -> Result<OsCheckpointMeta, CognitiveMemoryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        tx.execute("DELETE FROM cm_core_blocks", [])?;
        for block in core_bank.list_blocks_ordered() {
            let role_json = serde_json::to_string(&block.role)?;
            let metadata_json = serde_json::to_string(&block.metadata)?;
            tx.execute(
                r#"
                INSERT INTO cm_core_blocks (
                    block_id, role_json, description, value, char_count, token_count,
                    char_limit, token_limit, read_only, render_priority, revision,
                    content_digest, created_at_ms, updated_at_ms, metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                "#,
                params![
                    block.id.as_str(),
                    role_json,
                    block.description,
                    block.value,
                    block.char_count as i64,
                    block.token_count as i64,
                    block.char_limit as i64,
                    block.token_limit as i64,
                    i32::from(block.read_only),
                    block.render_priority,
                    block.revision.value() as i64,
                    block.content_digest.as_hex(),
                    block.created_at_ms,
                    block.updated_at_ms,
                    metadata_json,
                ],
            )?;
        }

        for rec in journal.records() {
            let kind_json = serde_json::to_string(&rec.kind)?;
            tx.execute(
                r#"
                INSERT OR REPLACE INTO cm_core_edit_journal (
                    sequence, block_id, prev_revision, new_revision, kind_json,
                    previous_value, new_value, unified_diff, rationale, timestamp_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                "#,
                params![
                    rec.sequence as i64,
                    rec.block_id.as_str(),
                    rec.previous_revision.value() as i64,
                    rec.new_revision.value() as i64,
                    kind_json,
                    rec.previous_value,
                    rec.new_value,
                    rec.unified_diff,
                    rec.rationale,
                    rec.timestamp_ms,
                ],
            )?;
        }

        for sess in recall_log.list_sessions() {
            let meta_json = serde_json::to_string(&sess.metadata)?;
            tx.execute(
                r#"
                INSERT OR REPLACE INTO cm_sessions (
                    session_id, title, started_at_ms, last_active_ms, closed_at_ms,
                    entry_count, total_tokens, metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                "#,
                params![
                    sess.session_id.as_str(),
                    sess.title,
                    sess.started_at_ms,
                    sess.last_active_at_ms,
                    sess.closed_at_ms,
                    sess.entry_count,
                    sess.total_tokens_ingested as i64,
                    meta_json,
                ],
            )?;
        }

        let all_entries =
            recall_log.search_by_date(TimeWindow::unbounded(), None, usize::MAX / 2);
        for entry in &all_entries {
            let tool_json = entry
                .tool_trace
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            let tags_json = serde_json::to_string(&entry.tags)?;
            let meta_json = serde_json::to_string(&entry.metadata)?;
            let parent_sum = entry.parent_summary_id.as_ref().map(|s| s.as_str());
            tx.execute(
                r#"
                INSERT OR REPLACE INTO cm_recall_entries (
                    sequence, entry_id, session_id, turn_index, timestamp_ms, role, content,
                    tool_trace_json, token_count, importance, residency, parent_summary_id,
                    content_digest, tags_json, metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                "#,
                params![
                    entry.sequence as i64,
                    entry.id.as_str(),
                    entry.session_id.as_str(),
                    entry.turn_index,
                    entry.timestamp_ms,
                    entry.role.as_str(),
                    entry.content,
                    tool_json,
                    entry.token_count as i64,
                    entry.importance,
                    entry.residency.as_str(),
                    parent_sum,
                    entry.content_digest.as_hex(),
                    tags_json,
                    meta_json,
                ],
            )?;
        }

        tx.execute("DELETE FROM cm_virtual_pages", [])?;
        let pages = page_table.list_pages();
        for page in &pages {
            let eids_json = serde_json::to_string(&page.entry_ids)?;
            let sum_id = page.summary_node_id.as_ref().map(|s| s.as_str());
            let evicted_tick = page.last_evicted_tick.map(|t| t as i64);
            tx.execute(
                r#"
                INSERT INTO cm_virtual_pages (
                    page_id, session_id, page_number, entry_ids_json, min_sequence, max_sequence,
                    min_timestamp_ms, max_timestamp_ms, token_count, max_importance, mean_importance,
                    residency, created_tick, last_access_tick, last_evicted_tick, access_count,
                    fault_in_count, reference_bit, summary_node_id, updated_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
                "#,
                params![
                    page.id.as_str(),
                    page.session_id.as_str(),
                    page.page_number,
                    eids_json,
                    page.min_sequence as i64,
                    page.max_sequence as i64,
                    page.min_timestamp_ms,
                    page.max_timestamp_ms,
                    page.token_count as i64,
                    page.max_importance,
                    page.mean_importance,
                    page.residency.as_str(),
                    page.created_tick as i64,
                    page.last_access_tick as i64,
                    evicted_tick,
                    page.access_count,
                    page.fault_in_count,
                    i32::from(page.reference_bit),
                    sum_id,
                    page.updated_at_ms,
                ],
            )?;
        }

        tx.execute("DELETE FROM cm_summary_nodes", [])?;
        let summaries = summary_buffer.all_nodes();
        for node in &summaries {
            let kw_json = serde_json::to_string(&node.extracted_keywords)?;
            let tools_json = serde_json::to_string(&node.tool_outcomes)?;
            let sp_json = serde_json::to_string(&node.source_page_ids)?;
            let se_json = serde_json::to_string(&node.source_entry_ids)?;
            let ch_json = serde_json::to_string(&node.child_summary_ids)?;
            tx.execute(
                r#"
                INSERT INTO cm_summary_nodes (
                    summary_id, session_id, level, summary_text, token_count,
                    keywords_json, tool_outcomes_json, source_pages_json, source_entries_json,
                    child_ids_json, superseded_by, active_in_buffer, window_start_ms, window_end_ms,
                    content_digest, created_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                "#,
                params![
                    node.id.as_str(),
                    node.session_id.as_ref().map(|s| s.as_str()),
                    i32::from(node.level.0),
                    node.summary_text,
                    node.token_count as i64,
                    kw_json,
                    tools_json,
                    sp_json,
                    se_json,
                    ch_json,
                    node.superseded_by.as_ref().map(|s| s.as_str()),
                    i32::from(node.active_in_buffer),
                    node.time_window.start_ms,
                    node.time_window.end_ms,
                    node.content_digest.as_hex(),
                    node.created_at_ms,
                ],
            )?;
        }

        let now = current_epoch_ms();
        let cfg_json = serde_json::to_string(config)?;
        let meta = OsCheckpointMeta {
            checkpoint_id: checkpoint_id.to_owned(),
            label: label.to_owned(),
            block_count: core_bank.block_count(),
            recall_count: all_entries.len(),
            page_count: pages.len(),
            summary_count: summaries.len(),
            created_at_ms: now,
        };
        tx.execute(
            r#"
            INSERT OR REPLACE INTO cm_os_checkpoints (
                checkpoint_id, label, config_json, block_count, recall_count,
                page_count, summary_count, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
            params![
                meta.checkpoint_id,
                meta.label,
                cfg_json,
                meta.block_count as i64,
                meta.recall_count as i64,
                meta.page_count as i64,
                meta.summary_count as i64,
                meta.created_at_ms,
            ],
        )?;

        tx.commit()?;
        Ok(meta)
    }

    /// Rehydrates all sessions, virtual pages, and summary nodes alongside core blocks and recall log.
    pub fn load_restored_components(
        &self,
        core_bank: &mut CoreMemoryBank,
        journal: &mut CoreEditJournal,
        recall_log: &mut RecallMemoryLog,
        page_table: &mut VirtualPageTable,
        summary_buffer: &mut HierarchicalSummaryBuffer,
    ) -> Result<Option<CognitiveMemoryConfig>, CognitiveMemoryError> {
        for block in self.load_core_blocks()? {
            core_bank.upsert_restored_block(block);
        }
        journal.restore_records(self.load_edit_records()?);

        {
            let mut stmt = self.conn.prepare(
                r#"
                SELECT session_id, title, started_at_ms, last_active_ms, closed_at_ms,
                       entry_count, total_tokens, metadata_json
                FROM cm_sessions
                "#,
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, u32>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, String>(7)?,
                ))
            })?;
            for item in rows {
                let (sid, title, started, last_act, closed, cnt, toks, meta_json) = item?;
                let metadata: MetadataMap = serde_json::from_str(&meta_json)?;
                recall_log.restore_session(SessionMetadata {
                    session_id: SessionId(sid),
                    title,
                    started_at_ms: started,
                    last_active_at_ms: last_act,
                    closed_at_ms: closed,
                    entry_count: cnt,
                    total_tokens_ingested: toks.max(0) as usize,
                    metadata,
                });
            }
        }

        for entry in self.query_recall_entries_sql(TimeWindow::unbounded(), None, usize::MAX / 2)? {
            recall_log.restore_entry(entry);
        }

        {
            let mut stmt = self.conn.prepare(
                r#"
                SELECT page_id, session_id, page_number, entry_ids_json, min_sequence, max_sequence,
                       min_timestamp_ms, max_timestamp_ms, token_count, max_importance, mean_importance,
                       residency, created_tick, last_access_tick, last_evicted_tick, access_count,
                       fault_in_count, reference_bit, summary_node_id, updated_at_ms
                FROM cm_virtual_pages
                ORDER BY min_sequence ASC
                "#,
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, f64>(9)?,
                    row.get::<_, f64>(10)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, i64>(12)?,
                    row.get::<_, i64>(13)?,
                    row.get::<_, Option<i64>>(14)?,
                    row.get::<_, u32>(15)?,
                    row.get::<_, u32>(16)?,
                    row.get::<_, i32>(17)?,
                    row.get::<_, Option<String>>(18)?,
                    row.get::<_, i64>(19)?,
                ))
            })?;
            for item in rows {
                let (
                    pid,
                    sid,
                    pnum,
                    eids_json,
                    min_seq,
                    max_seq,
                    min_ts,
                    max_ts,
                    tok_cnt,
                    max_imp,
                    mean_imp,
                    res_tag,
                    c_tick,
                    la_tick,
                    le_tick,
                    acc_cnt,
                    fault_cnt,
                    ref_bit,
                    sum_id,
                    upd_ms,
                ) = item?;
                let entry_ids: Vec<RecallEntryId> = serde_json::from_str(&eids_json)?;
                page_table.restore_page(VirtualPage {
                    id: PageId::from_raw(pid),
                    session_id: SessionId(sid),
                    page_number: pnum,
                    entry_ids,
                    min_sequence: min_seq.max(0) as u64,
                    max_sequence: max_seq.max(0) as u64,
                    min_timestamp_ms: min_ts,
                    max_timestamp_ms: max_ts,
                    token_count: tok_cnt.max(0) as usize,
                    max_importance: max_imp,
                    mean_importance: mean_imp,
                    residency: PageResidency::from_tag(&res_tag),
                    created_tick: c_tick.max(0) as u64,
                    last_access_tick: la_tick.max(0) as u64,
                    last_evicted_tick: le_tick.map(|t| t.max(0) as u64),
                    access_count: acc_cnt,
                    fault_in_count: fault_cnt,
                    reference_bit: ref_bit != 0,
                    summary_node_id: sum_id.map(SummaryNodeId::from_raw),
                    updated_at_ms: upd_ms,
                });
            }
        }

        {
            let mut stmt = self.conn.prepare(
                r#"
                SELECT summary_id, session_id, level, summary_text, token_count,
                       keywords_json, tool_outcomes_json, source_pages_json, source_entries_json,
                       child_ids_json, superseded_by, active_in_buffer, window_start_ms, window_end_ms,
                       content_digest, created_at_ms
                FROM cm_summary_nodes
                ORDER BY created_at_ms ASC
                "#,
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i32>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, i32>(11)?,
                    row.get::<_, Option<i64>>(12)?,
                    row.get::<_, Option<i64>>(13)?,
                    row.get::<_, String>(14)?,
                    row.get::<_, i64>(15)?,
                ))
            })?;
            for item in rows {
                let (
                    sid_raw,
                    sess_opt,
                    lvl,
                    text,
                    toks,
                    kw_j,
                    tools_j,
                    sp_j,
                    se_j,
                    ch_j,
                    sup_opt,
                    act,
                    ws,
                    we,
                    dig,
                    cat,
                ) = item?;
                summary_buffer.restore_node(SummaryNode {
                    id: SummaryNodeId::from_raw(sid_raw),
                    session_id: sess_opt.map(SessionId),
                    level: SummaryLevel(lvl.clamp(0, 10) as u8),
                    summary_text: text,
                    token_count: toks.max(0) as usize,
                    extracted_keywords: serde_json::from_str(&kw_j)?,
                    tool_outcomes: serde_json::from_str(&tools_j)?,
                    source_page_ids: serde_json::from_str(&sp_j)?,
                    source_entry_ids: serde_json::from_str(&se_j)?,
                    child_summary_ids: serde_json::from_str(&ch_j)?,
                    superseded_by: sup_opt.map(SummaryNodeId::from_raw),
                    active_in_buffer: act != 0,
                    time_window: TimeWindow {
                        start_ms: ws,
                        end_ms: we,
                    },
                    content_digest: ContentDigest::from_hex_unchecked(dig),
                    created_at_ms: cat,
                });
            }
        }

        let latest_cfg_json: Option<String> = self
            .conn
            .query_row(
                "SELECT config_json FROM cm_os_checkpoints ORDER BY created_at_ms DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        let cfg = latest_cfg_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        Ok(cfg)
    }
}
