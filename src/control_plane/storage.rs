//! SQLite persistence and parameterized filter/pagination projection engine
//! backing Mission Control sessions, turns, background tasks, schedules,
//! human-in-the-loop approvals, execution traces, memory graph, and config revisions.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::types::ToSql;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::control_plane::error::{ControlPlaneError, CpResult, now_epoch_ms};

const CONTROL_PLANE_SCHEMA_SQL: &str = r#"
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS cp_chat_sessions (
    session_id         TEXT PRIMARY KEY,
    title              TEXT NOT NULL,
    channel            TEXT NOT NULL DEFAULT 'studio',
    agent_profile      TEXT NOT NULL DEFAULT 'default',
    model_id           TEXT NOT NULL DEFAULT 'claude-sonnet-4',
    status             TEXT NOT NULL DEFAULT 'active',
    parent_session_id  TEXT,
    pinned             INTEGER NOT NULL DEFAULT 0,
    tags_json          TEXT NOT NULL DEFAULT '[]',
    system_prompt      TEXT NOT NULL DEFAULT '',
    message_count      INTEGER NOT NULL DEFAULT 0,
    total_tokens       INTEGER NOT NULL DEFAULT 0,
    total_cost_micros  INTEGER NOT NULL DEFAULT 0,
    created_at_ms      INTEGER NOT NULL,
    updated_at_ms      INTEGER NOT NULL,
    archived_at_ms     INTEGER
);
CREATE INDEX IF NOT EXISTS idx_cp_sessions_status_updated
    ON cp_chat_sessions(status, updated_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_cp_sessions_channel
    ON cp_chat_sessions(channel, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS cp_chat_messages (
    message_id         TEXT PRIMARY KEY,
    session_id         TEXT NOT NULL REFERENCES cp_chat_sessions(session_id) ON DELETE CASCADE,
    turn_id            TEXT,
    seq_no             INTEGER NOT NULL,
    role               TEXT NOT NULL,
    content            TEXT NOT NULL,
    tool_calls_json    TEXT NOT NULL DEFAULT '[]',
    citations_json     TEXT NOT NULL DEFAULT '[]',
    token_count        INTEGER NOT NULL DEFAULT 0,
    latency_ms         INTEGER NOT NULL DEFAULT 0,
    created_at_ms      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cp_messages_session_seq
    ON cp_chat_messages(session_id, seq_no ASC);

CREATE TABLE IF NOT EXISTS cp_agent_turns (
    turn_id            TEXT PRIMARY KEY,
    session_id         TEXT NOT NULL REFERENCES cp_chat_sessions(session_id) ON DELETE CASCADE,
    status             TEXT NOT NULL,
    prompt_preview     TEXT NOT NULL,
    active_tool        TEXT,
    step_count         INTEGER NOT NULL DEFAULT 0,
    input_tokens       INTEGER NOT NULL DEFAULT 0,
    output_tokens      INTEGER NOT NULL DEFAULT 0,
    cost_micros        INTEGER NOT NULL DEFAULT 0,
    error_text         TEXT,
    started_at_ms      INTEGER NOT NULL,
    finished_at_ms     INTEGER
);
CREATE INDEX IF NOT EXISTS idx_cp_turns_session_started
    ON cp_agent_turns(session_id, started_at_ms DESC);

CREATE TABLE IF NOT EXISTS cp_background_tasks (
    task_id            TEXT PRIMARY KEY,
    kind               TEXT NOT NULL,
    title              TEXT NOT NULL,
    status             TEXT NOT NULL,
    priority           INTEGER NOT NULL DEFAULT 50,
    progress_pct       INTEGER NOT NULL DEFAULT 0,
    session_id         TEXT,
    worker_name        TEXT NOT NULL DEFAULT 'bg-worker',
    depends_on_task_id TEXT,
    payload_json       TEXT NOT NULL DEFAULT '{}',
    result_json        TEXT,
    logs_json          TEXT NOT NULL DEFAULT '[]',
    error_text         TEXT,
    retry_count        INTEGER NOT NULL DEFAULT 0,
    max_retries        INTEGER NOT NULL DEFAULT 2,
    created_at_ms      INTEGER NOT NULL,
    started_at_ms      INTEGER,
    updated_at_ms      INTEGER NOT NULL,
    finished_at_ms     INTEGER
);
CREATE INDEX IF NOT EXISTS idx_cp_tasks_status_prio
    ON cp_background_tasks(status, priority DESC, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS cp_schedules (
    schedule_id        TEXT PRIMARY KEY,
    name               TEXT NOT NULL,
    cron_expr          TEXT NOT NULL,
    timezone           TEXT NOT NULL,
    prompt             TEXT NOT NULL,
    target_channel     TEXT NOT NULL DEFAULT 'studio',
    enabled            INTEGER NOT NULL DEFAULT 1,
    misfire_policy     TEXT NOT NULL DEFAULT 'fire_once',
    max_runtime_secs   INTEGER NOT NULL DEFAULT 300,
    tags_json          TEXT NOT NULL DEFAULT '[]',
    last_run_at_ms     INTEGER,
    next_run_at_ms     INTEGER,
    run_count          INTEGER NOT NULL DEFAULT 0,
    last_status        TEXT,
    created_at_ms      INTEGER NOT NULL,
    updated_at_ms      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cp_schedules_enabled_next
    ON cp_schedules(enabled, next_run_at_ms ASC);

CREATE TABLE IF NOT EXISTS cp_approval_requests (
    approval_id              TEXT PRIMARY KEY,
    session_id               TEXT,
    turn_id                  TEXT,
    tool_name                TEXT NOT NULL,
    risk_level               TEXT NOT NULL,
    summary                  TEXT NOT NULL,
    arguments_json           TEXT NOT NULL DEFAULT '{}',
    policy_rule              TEXT NOT NULL DEFAULT 'default_gate',
    status                   TEXT NOT NULL DEFAULT 'pending',
    requested_by             TEXT NOT NULL DEFAULT 'main_agent',
    decided_by               TEXT,
    decision_reason          TEXT,
    modified_arguments_json  TEXT,
    expires_at_ms            INTEGER NOT NULL,
    created_at_ms            INTEGER NOT NULL,
    decided_at_ms            INTEGER
);
CREATE INDEX IF NOT EXISTS idx_cp_approvals_status_created
    ON cp_approval_requests(status, created_at_ms DESC);

CREATE TABLE IF NOT EXISTS cp_trace_spans (
    span_id            TEXT PRIMARY KEY,
    trace_id           TEXT NOT NULL,
    parent_span_id     TEXT,
    session_id         TEXT,
    operation_name     TEXT NOT NULL,
    component          TEXT NOT NULL,
    model_id           TEXT,
    status             TEXT NOT NULL DEFAULT 'ok',
    start_ms           INTEGER NOT NULL,
    end_ms             INTEGER NOT NULL,
    duration_ms        INTEGER NOT NULL,
    input_tokens       INTEGER NOT NULL DEFAULT 0,
    output_tokens      INTEGER NOT NULL DEFAULT 0,
    cached_tokens      INTEGER NOT NULL DEFAULT 0,
    cost_micros        INTEGER NOT NULL DEFAULT 0,
    attributes_json    TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_cp_spans_trace_start
    ON cp_trace_spans(trace_id, start_ms ASC);
CREATE INDEX IF NOT EXISTS idx_cp_spans_session_start
    ON cp_trace_spans(session_id, start_ms DESC);

CREATE TABLE IF NOT EXISTS cp_memory_nodes (
    node_id            TEXT PRIMARY KEY,
    namespace          TEXT NOT NULL DEFAULT 'default',
    kind               TEXT NOT NULL,
    label              TEXT NOT NULL,
    summary            TEXT NOT NULL,
    content            TEXT NOT NULL,
    importance         REAL NOT NULL DEFAULT 0.5,
    access_count       INTEGER NOT NULL DEFAULT 0,
    tags_json          TEXT NOT NULL DEFAULT '[]',
    created_at_ms      INTEGER NOT NULL,
    updated_at_ms      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cp_mem_nodes_ns_kind
    ON cp_memory_nodes(namespace, kind, importance DESC);

CREATE TABLE IF NOT EXISTS cp_memory_edges (
    edge_id            TEXT PRIMARY KEY,
    source_id          TEXT NOT NULL REFERENCES cp_memory_nodes(node_id) ON DELETE CASCADE,
    target_id          TEXT NOT NULL REFERENCES cp_memory_nodes(node_id) ON DELETE CASCADE,
    relation           TEXT NOT NULL,
    weight             REAL NOT NULL DEFAULT 1.0,
    evidence           TEXT NOT NULL DEFAULT '',
    created_at_ms      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cp_mem_edges_src
    ON cp_memory_edges(source_id);
CREATE INDEX IF NOT EXISTS idx_cp_mem_edges_dst
    ON cp_memory_edges(target_id);

CREATE TABLE IF NOT EXISTS cp_config_revisions (
    revision_id        TEXT PRIMARY KEY,
    target_kind        TEXT NOT NULL,
    target_key         TEXT NOT NULL,
    author             TEXT NOT NULL,
    comment            TEXT NOT NULL,
    content_text       TEXT NOT NULL,
    sha256_hex         TEXT NOT NULL,
    created_at_ms      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cp_cfg_rev_target
    ON cp_config_revisions(target_kind, target_key, created_at_ms DESC);
"#;

/// Escapes `%`, `_`, and `\` metacharacters for safe SQLite `LIKE ? ESCAPE '\'` predicates.
pub fn escape_sql_like_pattern(needle: &str) -> String {
    let mut escaped = String::with_capacity(needle.len() + 4);
    escaped.push('%');
    for ch in needle.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push('%');
    escaped
}

/// Owned SQL parameter value supporting dynamic filter composition without string interpolation.
#[derive(Debug, Clone)]
pub enum SqlParamValue {
    Text(String),
    Int(i64),
    Float(f64),
    Null,
}

impl ToSql for SqlParamValue {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        match self {
            Self::Text(s) => s.to_sql(),
            Self::Int(n) => n.to_sql(),
            Self::Float(f) => f.to_sql(),
            Self::Null => rusqlite::types::Null.to_sql(),
        }
    }
}

/// Composable SQL `WHERE` filter builder tracking positional `?N` parameters safely.
#[derive(Debug, Clone, Default)]
pub struct SqlWhereBuilder {
    clauses: Vec<String>,
    params: Vec<SqlParamValue>,
}

impl SqlWhereBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_eq_text(&mut self, column: &str, value: Option<&str>) {
        if let Some(v) = value.map(str::trim).filter(|s| !s.is_empty()) {
            let idx = self.params.len() + 1;
            self.clauses.push(format!("{column} = ?{idx}"));
            self.params.push(SqlParamValue::Text(v.to_string()));
        }
    }

    pub fn push_eq_int(&mut self, column: &str, value: Option<i64>) {
        if let Some(v) = value {
            let idx = self.params.len() + 1;
            self.clauses.push(format!("{column} = ?{idx}"));
            self.params.push(SqlParamValue::Int(v));
        }
    }

    pub fn push_min_int(&mut self, column: &str, min_val: Option<i64>) {
        if let Some(v) = min_val {
            let idx = self.params.len() + 1;
            self.clauses.push(format!("{column} >= ?{idx}"));
            self.params.push(SqlParamValue::Int(v));
        }
    }

    pub fn push_max_int(&mut self, column: &str, max_val: Option<i64>) {
        if let Some(v) = max_val {
            let idx = self.params.len() + 1;
            self.clauses.push(format!("{column} <= ?{idx}"));
            self.params.push(SqlParamValue::Int(v));
        }
    }

    pub fn push_like_any(&mut self, columns: &[&str], search: Option<&str>) {
        let Some(q) = search.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if columns.is_empty() {
            return;
        }
        let idx = self.params.len() + 1;
        let pattern = escape_sql_like_pattern(q);
        self.params.push(SqlParamValue::Text(pattern));
        let sub: Vec<String> = columns
            .iter()
            .map(|col| format!("LOWER({col}) LIKE LOWER(?{idx}) ESCAPE '\\'"))
            .collect();
        self.clauses.push(format!("({})", sub.join(" OR ")));
    }

    pub fn push_raw_clause(&mut self, sql_predicate: impl Into<String>) {
        self.clauses.push(sql_predicate.into());
    }

    pub fn where_sql(&self) -> String {
        if self.clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", self.clauses.join(" AND "))
        }
    }

    pub fn params_slice(&self) -> &[SqlParamValue] {
        &self.params
    }

    pub fn params_with_limit_offset(&self, limit: usize, offset: usize) -> (Vec<SqlParamValue>, usize, usize) {
        let mut out = self.params.clone();
        let lim_idx = out.len() + 1;
        out.push(SqlParamValue::Int(limit as i64));
        let off_idx = out.len() + 1;
        out.push(SqlParamValue::Int(offset as i64));
        (out, lim_idx, off_idx)
    }
}

/// Aggregated Mission Control dashboard KPI counters computed in a single SQLite snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionControlOverview {
    pub active_sessions: u64,
    pub archived_sessions: u64,
    pub total_messages: u64,
    pub running_turns: u64,
    pub queued_tasks: u64,
    pub running_tasks: u64,
    pub failed_tasks: u64,
    pub enabled_schedules: u64,
    pub pending_approvals: u64,
    pub trace_spans_total: u64,
    pub total_tokens_consumed: u64,
    pub total_cost_micros: u64,
    pub memory_nodes_total: u64,
    pub memory_edges_total: u64,
    pub snapshot_at_ms: i64,
}

/// Thread-safe SQLite repository backing all Control Plane & Studio domain projections.
#[derive(Clone)]
pub struct ControlPlaneStore {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for ControlPlaneStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlPlaneStore").finish_non_exhaustive()
    }
}

impl ControlPlaneStore {
    pub fn open_in_memory() -> CpResult<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    pub fn open_file(path: impl AsRef<Path>) -> CpResult<Self> {
        let target = path.as_ref();
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                ControlPlaneError::database(format!(
                    "failed to create database directory `{}`: {e}",
                    parent.display()
                ))
            })?;
        }
        let conn = Connection::open(target)?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        let _ = conn.pragma_update(None, "busy_timeout", 5000);
        Self::from_connection(conn)
    }

    pub fn from_connection(conn: Connection) -> CpResult<Self> {
        conn.execute_batch(CONTROL_PLANE_SCHEMA_SQL)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn lock_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Executes a closure inside an `IMMEDIATE` write transaction for atomic multi-table updates.
    pub fn with_write_tx<T, F>(&self, op: F) -> CpResult<T>
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> CpResult<T>,
    {
        let mut guard = self.lock_conn();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = op(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Computes live Mission Control overview KPIs across all subsystems.
    pub fn overview_snapshot(&self) -> CpResult<MissionControlOverview> {
        let conn = self.lock_conn();
        let scalar = |sql: &str| -> CpResult<u64> {
            let val: i64 = conn.query_row(sql, [], |r| r.get(0))?;
            Ok(u64::try_from(val.max(0)).unwrap_or(0))
        };

        Ok(MissionControlOverview {
            active_sessions: scalar(
                "SELECT COUNT(*) FROM cp_chat_sessions WHERE status = 'active'",
            )?,
            archived_sessions: scalar(
                "SELECT COUNT(*) FROM cp_chat_sessions WHERE status = 'archived'",
            )?,
            total_messages: scalar("SELECT COUNT(*) FROM cp_chat_messages")?,
            running_turns: scalar(
                "SELECT COUNT(*) FROM cp_agent_turns WHERE status IN ('running', 'awaiting_approval')",
            )?,
            queued_tasks: scalar(
                "SELECT COUNT(*) FROM cp_background_tasks WHERE status = 'queued'",
            )?,
            running_tasks: scalar(
                "SELECT COUNT(*) FROM cp_background_tasks WHERE status = 'running'",
            )?,
            failed_tasks: scalar(
                "SELECT COUNT(*) FROM cp_background_tasks WHERE status = 'failed'",
            )?,
            enabled_schedules: scalar(
                "SELECT COUNT(*) FROM cp_schedules WHERE enabled = 1",
            )?,
            pending_approvals: scalar(
                "SELECT COUNT(*) FROM cp_approval_requests WHERE status = 'pending'",
            )?,
            trace_spans_total: scalar("SELECT COUNT(*) FROM cp_trace_spans")?,
            total_tokens_consumed: scalar(
                "SELECT COALESCE(SUM(total_tokens), 0) FROM cp_chat_sessions",
            )?,
            total_cost_micros: scalar(
                "SELECT COALESCE(SUM(total_cost_micros), 0) FROM cp_chat_sessions",
            )?,
            memory_nodes_total: scalar("SELECT COUNT(*) FROM cp_memory_nodes")?,
            memory_edges_total: scalar("SELECT COUNT(*) FROM cp_memory_edges")?,
            snapshot_at_ms: now_epoch_ms(),
        })
    }

    /// Seeds realistic initial demo/boot diagnostics data if the store is completely empty.
    pub fn seed_welcome_session_if_empty(&self) -> CpResult<bool> {
        let now = now_epoch_ms();
        self.with_write_tx(|tx| {
            let existing: i64 =
                tx.query_row("SELECT COUNT(*) FROM cp_chat_sessions", [], |r| r.get(0))?;
            if existing > 0 {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO cp_chat_sessions (
                    session_id, title, channel, agent_profile, model_id, status,
                    pinned, tags_json, system_prompt, message_count, total_tokens,
                    total_cost_micros, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, 'studio', 'architect', 'claude-sonnet-4', 'active', 1, ?3, ?4, 1, 48, 144, ?5, ?5)",
                params![
                    "sess_welcome",
                    "Mission Control System Console",
                    "[\"system\",\"onboarding\"]",
                    "You are Aumn-Agent operating inside Local Mission Control Studio.",
                    now,
                ],
            )?;
            tx.execute(
                "INSERT INTO cp_chat_messages (
                    message_id, session_id, seq_no, role, content, token_count, created_at_ms
                 ) VALUES (?1, 'sess_welcome', 1, 'assistant', ?2, 48, ?3)",
                params![
                    "msg_welcome_01",
                    "Mission Control Web Studio is online. Live SSE event streaming, background tasks, schedules, and approval gates are active.",
                    now,
                ],
            )?;
            Ok(true)
        })
    }
}

pub fn parse_json_string_vec(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

pub fn encode_json_string_vec(items: &[String]) -> String {
    serde_json::to_string(items).unwrap_or_else(|_| "[]".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_store_initializes_schema_and_where_builder_escapes_like() {
        let store = ControlPlaneStore::open_in_memory().unwrap();
        assert!(store.seed_welcome_session_if_empty().unwrap());
        assert!(!store.seed_welcome_session_if_empty().unwrap());

        let overview = store.overview_snapshot().unwrap();
        assert_eq!(overview.active_sessions, 1);
        assert_eq!(overview.total_messages, 1);

        let mut wb = SqlWhereBuilder::new();
        wb.push_eq_text("status", Some("active"));
        wb.push_like_any(&["title", "channel"], Some("100%_test"));
        assert!(wb.where_sql().contains("status = ?1"));
        assert!(wb.where_sql().contains("ESCAPE '\\'"));
        assert_eq!(wb.params_slice().len(), 2);
    }
}
