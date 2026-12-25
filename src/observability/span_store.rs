//! Persistent SQLite Span & Trace Summary Store (`SqliteSpanStore`).
//!
//! Stores OpenTelemetry GenAI `SpanData` records with normalized indexed columns
//! (`trace_id`, `gen_ai_operation`, `gen_ai_model`, `tool_name`, `status_code`,
//! `start_time_ns`, token counters) alongside lossless JSON payloads, plus
//! materialized `otel_trace_summaries` and a `SqliteSpanProcessor`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::observability::collector::{AssembledTrace, SpanProcessor, assemble_trace_tree};
use crate::observability::ids::{SpanId, TraceFlags, TraceId};
use crate::observability::semconv::AttributeValue;
use crate::observability::span::{
    InstrumentationScope, ResourceDescriptor, SpanData, SpanEvent, SpanKind, SpanLink, SpanStatus,
};

const SPAN_STORE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS otel_spans (
    trace_id            TEXT NOT NULL,
    span_id             TEXT NOT NULL,
    parent_span_id      TEXT,
    name                TEXT NOT NULL,
    kind                INTEGER NOT NULL,
    start_time_ns       INTEGER NOT NULL,
    end_time_ns         INTEGER NOT NULL,
    duration_ns         INTEGER NOT NULL,
    status_code         INTEGER NOT NULL,
    error_message       TEXT,
    trace_flags         INTEGER NOT NULL,
    trace_state         TEXT NOT NULL,
    service_name        TEXT NOT NULL,
    gen_ai_system       TEXT,
    gen_ai_operation    TEXT,
    gen_ai_model        TEXT,
    tool_name           TEXT,
    agent_name          TEXT,
    conversation_id     TEXT,
    input_tokens        INTEGER NOT NULL DEFAULT 0,
    output_tokens       INTEGER NOT NULL DEFAULT 0,
    cached_tokens       INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens    INTEGER NOT NULL DEFAULT 0,
    attributes_json     TEXT NOT NULL,
    events_json         TEXT NOT NULL,
    links_json          TEXT NOT NULL,
    resource_json       TEXT NOT NULL,
    scope_json          TEXT NOT NULL,
    PRIMARY KEY (trace_id, span_id)
);

CREATE INDEX IF NOT EXISTS idx_otel_spans_start ON otel_spans(start_time_ns DESC);
CREATE INDEX IF NOT EXISTS idx_otel_spans_op_time ON otel_spans(gen_ai_operation, start_time_ns DESC);
CREATE INDEX IF NOT EXISTS idx_otel_spans_model_time ON otel_spans(gen_ai_model, start_time_ns DESC);
CREATE INDEX IF NOT EXISTS idx_otel_spans_conv ON otel_spans(conversation_id, start_time_ns DESC);
CREATE INDEX IF NOT EXISTS idx_otel_spans_status ON otel_spans(status_code, start_time_ns DESC);

CREATE TABLE IF NOT EXISTS otel_trace_summaries (
    trace_id                TEXT PRIMARY KEY,
    root_span_name          TEXT NOT NULL,
    service_name            TEXT NOT NULL,
    conversation_id         TEXT,
    first_seen_ns           INTEGER NOT NULL,
    last_seen_ns            INTEGER NOT NULL,
    span_count              INTEGER NOT NULL DEFAULT 0,
    error_count             INTEGER NOT NULL DEFAULT 0,
    total_input_tokens      INTEGER NOT NULL DEFAULT 0,
    total_output_tokens     INTEGER NOT NULL DEFAULT 0,
    total_cached_tokens     INTEGER NOT NULL DEFAULT 0,
    total_reasoning_tokens  INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_otel_traces_last_seen ON otel_trace_summaries(last_seen_ns DESC);
"#;

/// Materialized summary row for fast trace listing and dashboard pagination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTraceSummary {
    pub trace_id: TraceId,
    pub root_span_name: String,
    pub service_name: String,
    pub conversation_id: Option<String>,
    pub first_seen_ns: u64,
    pub last_seen_ns: u64,
    pub span_count: u64,
    pub error_count: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_reasoning_tokens: u64,
}

/// Aggregate model usage and latency statistics computed directly in SQLite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageAggregate {
    pub model: String,
    pub system: Option<String>,
    pub call_count: u64,
    pub error_count: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_reasoning_tokens: u64,
    pub avg_duration_ms: f64,
}

/// Filter options when listing traces from `SqliteSpanStore`.
#[derive(Debug, Clone, Default)]
pub struct TraceListFilter {
    pub errors_only: bool,
    pub conversation_id: Option<String>,
    pub since_ns: Option<u64>,
    pub until_ns: Option<u64>,
    pub limit: usize,
    pub offset: usize,
}

/// Thread-safe SQLite-backed OpenTelemetry GenAI Span Store.
#[derive(Clone)]
pub struct SqliteSpanStore {
    conn: Arc<Mutex<Connection>>,
}

impl fmt::Debug for SqliteSpanStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteSpanStore").finish_non_exhaustive()
    }
}

impl SqliteSpanStore {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let conn = Connection::open(path.as_ref())
            .with_context(|| format!("failed opening span store at {:?}", path.as_ref()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> anyhow::Result<Self> {
        conn.execute_batch(SPAN_STORE_SCHEMA)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn insert_span(&self, span: &SpanData) -> anyhow::Result<()> {
        self.insert_batch(std::slice::from_ref(span))
    }

    /// Persist a batch of completed `SpanData` records atomically within a single write transaction.
    pub fn insert_batch(&self, spans: &[SpanData]) -> anyhow::Result<()> {
        if spans.is_empty() {
            return Ok(());
        }
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for span in spans {
            write_span_in_tx(&tx, span)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_span(&self, trace_id: TraceId, span_id: SpanId) -> anyhow::Result<Option<SpanData>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT trace_id, span_id, parent_span_id, name, kind, start_time_ns, end_time_ns,
                    status_code, error_message, trace_flags, trace_state,
                    attributes_json, events_json, links_json, resource_json, scope_json
             FROM otel_spans WHERE trace_id = ?1 AND span_id = ?2",
        )?;
        let row = stmt
            .query_row(params![trace_id.to_hex(), span_id.to_hex()], decode_span_row)
            .optional()?;
        Ok(row)
    }

    pub fn get_trace_spans(&self, trace_id: TraceId) -> anyhow::Result<Vec<SpanData>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT trace_id, span_id, parent_span_id, name, kind, start_time_ns, end_time_ns,
                    status_code, error_message, trace_flags, trace_state,
                    attributes_json, events_json, links_json, resource_json, scope_json
             FROM otel_spans WHERE trace_id = ?1 ORDER BY start_time_ns ASC",
        )?;
        let rows = stmt.query_map(params![trace_id.to_hex()], decode_span_row)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn load_assembled_trace(&self, trace_id: TraceId) -> anyhow::Result<AssembledTrace> {
        let spans = self.get_trace_spans(trace_id)?;
        Ok(assemble_trace_tree(trace_id, spans))
    }

    pub fn query_spans_by_operation(
        &self,
        operation: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<SpanData>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT trace_id, span_id, parent_span_id, name, kind, start_time_ns, end_time_ns,
                    status_code, error_message, trace_flags, trace_state,
                    attributes_json, events_json, links_json, resource_json, scope_json
             FROM otel_spans WHERE gen_ai_operation = ?1
             ORDER BY start_time_ns DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![operation, limit.max(1) as i64], decode_span_row)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn list_traces(&self, filter: &TraceListFilter) -> anyhow::Result<Vec<StoredTraceSummary>> {
        let limit = if filter.limit == 0 { 50 } else { filter.limit };
        let since = filter.since_ns.map(clamp_i64).unwrap_or(0);
        let until = filter.until_ns.map(clamp_i64).unwrap_or(i64::MAX);
        let min_errors: i64 = if filter.errors_only { 1 } else { 0 };

        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT trace_id, root_span_name, service_name, conversation_id,
                    first_seen_ns, last_seen_ns, span_count, error_count,
                    total_input_tokens, total_output_tokens, total_cached_tokens, total_reasoning_tokens
             FROM otel_trace_summaries
             WHERE last_seen_ns >= ?1 AND first_seen_ns <= ?2
               AND error_count >= ?3
               AND (?4 IS NULL OR conversation_id = ?4)
             ORDER BY last_seen_ns DESC LIMIT ?5 OFFSET ?6",
        )?;
        let rows = stmt.query_map(
            params![
                since,
                until,
                min_errors,
                filter.conversation_id.as_deref(),
                limit as i64,
                filter.offset as i64,
            ],
            |row| {
                let tid_str: String = row.get(0)?;
                let trace_id = TraceId::parse_hex(&tid_str, false).unwrap_or(TraceId::INVALID);
                Ok(StoredTraceSummary {
                    trace_id,
                    root_span_name: row.get(1)?,
                    service_name: row.get(2)?,
                    conversation_id: row.get(3)?,
                    first_seen_ns: row.get::<_, i64>(4)?.max(0) as u64,
                    last_seen_ns: row.get::<_, i64>(5)?.max(0) as u64,
                    span_count: row.get::<_, i64>(6)?.max(0) as u64,
                    error_count: row.get::<_, i64>(7)?.max(0) as u64,
                    total_input_tokens: row.get::<_, i64>(8)?.max(0) as u64,
                    total_output_tokens: row.get::<_, i64>(9)?.max(0) as u64,
                    total_cached_tokens: row.get::<_, i64>(10)?.max(0) as u64,
                    total_reasoning_tokens: row.get::<_, i64>(11)?.max(0) as u64,
                })
            },
        )?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn aggregate_model_stats(
        &self,
        since_ns: u64,
        until_ns: u64,
    ) -> anyhow::Result<Vec<ModelUsageAggregate>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT gen_ai_model, MAX(gen_ai_system), COUNT(*),
                    SUM(CASE WHEN status_code = 2 THEN 1 ELSE 0 END),
                    SUM(input_tokens), SUM(output_tokens), SUM(cached_tokens),
                    SUM(reasoning_tokens), AVG(duration_ns)
             FROM otel_spans
             WHERE gen_ai_model IS NOT NULL AND start_time_ns >= ?1 AND start_time_ns <= ?2
             GROUP BY gen_ai_model ORDER BY SUM(input_tokens + output_tokens) DESC",
        )?;
        let rows = stmt.query_map(
            params![clamp_i64(since_ns), clamp_i64(until_ns)],
            |row| {
                let avg_ns: f64 = row.get::<_, Option<f64>>(8)?.unwrap_or(0.0);
                Ok(ModelUsageAggregate {
                    model: row.get(0)?,
                    system: row.get(1)?,
                    call_count: row.get::<_, i64>(2)?.max(0) as u64,
                    error_count: row.get::<_, i64>(3)?.max(0) as u64,
                    total_input_tokens: row.get::<_, i64>(4)?.max(0) as u64,
                    total_output_tokens: row.get::<_, i64>(5)?.max(0) as u64,
                    total_cached_tokens: row.get::<_, i64>(6)?.max(0) as u64,
                    total_reasoning_tokens: row.get::<_, i64>(7)?.max(0) as u64,
                    avg_duration_ms: avg_ns / 1_000_000.0,
                })
            },
        )?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    /// Retention pruning removing traces whose `last_seen_ns < cutoff_ns`, returning deleted span count.
    pub fn prune_older_than(&self, cutoff_ns: u64) -> anyhow::Result<usize> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cutoff = clamp_i64(cutoff_ns);
        let deleted_spans = tx.execute(
            "DELETE FROM otel_spans WHERE trace_id IN (
                SELECT trace_id FROM otel_trace_summaries WHERE last_seen_ns < ?1
             )",
            params![cutoff],
        )?;
        tx.execute(
            "DELETE FROM otel_trace_summaries WHERE last_seen_ns < ?1",
            params![cutoff],
        )?;
        tx.commit()?;
        Ok(deleted_spans)
    }

    pub fn span_count(&self) -> anyhow::Result<u64> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let count: i64 = guard.query_row("SELECT COUNT(*) FROM otel_spans", [], |r| r.get(0))?;
        Ok(count.max(0) as u64)
    }

    pub(crate) fn query_spans_where(
        &self,
        where_sql: &str,
        sql_params: &[crate::observability::query_parser::SqlParamValue],
    ) -> anyhow::Result<Vec<SpanData>> {
        use crate::observability::query_parser::SqlParamValue;
        use rusqlite::types::ToSql;

        let sql = format!(
            "SELECT trace_id, span_id, parent_span_id, name, kind, start_time_ns, end_time_ns,
                    status_code, error_message, trace_flags, trace_state,
                    attributes_json, events_json, links_json, resource_json, scope_json
             FROM otel_spans WHERE {where_sql} ORDER BY start_time_ns DESC"
        );
        let boxed: Vec<Box<dyn ToSql>> = sql_params
            .iter()
            .map(|p| -> Box<dyn ToSql> {
                match p {
                    SqlParamValue::Text(s) => Box::new(s.clone()),
                    SqlParamValue::Int(i) => Box::new(*i),
                    SqlParamValue::Float(f) => Box::new(*f),
                }
            })
            .collect();
        let refs: Vec<&dyn ToSql> = boxed.iter().map(AsRef::as_ref).collect();
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map(refs.as_slice(), decode_span_row)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }
}

fn clamp_i64(val: u64) -> i64 {
    i64::try_from(val).unwrap_or(i64::MAX)
}

fn write_span_in_tx(tx: &rusqlite::Transaction<'_>, span: &SpanData) -> anyhow::Result<()> {
    let summary = span.extract_genai_summary();
    let cached_total = summary
        .usage
        .cache_read_input_tokens
        .saturating_add(summary.usage.cache_creation_input_tokens);
    let attrs_json = serde_json::to_string(&span.attributes)?;
    let events_json = serde_json::to_string(&span.events)?;
    let links_json = serde_json::to_string(&span.links)?;
    let resource_json = serde_json::to_string(&span.resource)?;
    let scope_json = serde_json::to_string(&span.scope)?;

    let tid_hex = span.trace_id.to_hex();
    let sid_hex = span.span_id.to_hex();
    let parent_hex = span.parent_span_id.filter(|p| p.is_valid()).map(SpanId::to_hex);
    let is_root = parent_hex.is_none();
    let err_flag: i64 = if span.status.is_error() { 1 } else { 0 };

    let inserted = tx.execute(
        "INSERT OR IGNORE INTO otel_spans (
            trace_id, span_id, parent_span_id, name, kind, start_time_ns, end_time_ns, duration_ns,
            status_code, error_message, trace_flags, trace_state, service_name,
            gen_ai_system, gen_ai_operation, gen_ai_model, tool_name, agent_name, conversation_id,
            input_tokens, output_tokens, cached_tokens, reasoning_tokens,
            attributes_json, events_json, links_json, resource_json, scope_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19,
                  ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28)",
        params![
            tid_hex,
            sid_hex,
            parent_hex,
            span.name,
            i64::from(span.kind.to_otlp_code()),
            clamp_i64(span.start_time_unix_nano),
            clamp_i64(span.end_time_unix_nano),
            clamp_i64(span.duration_ns()),
            i64::from(span.status.to_otlp_code()),
            span.status.message(),
            i64::from(span.trace_flags.bits()),
            span.trace_state,
            span.resource.service_name,
            summary.system,
            summary.operation,
            summary.model,
            summary.tool_name,
            summary.agent_name,
            summary.conversation_id,
            clamp_i64(summary.usage.input_tokens),
            clamp_i64(summary.usage.output_tokens),
            clamp_i64(cached_total),
            clamp_i64(summary.usage.reasoning_tokens),
            attrs_json,
            events_json,
            links_json,
            resource_json,
            scope_json,
        ],
    )?;

    if inserted > 0 {
        tx.execute(
            "INSERT INTO otel_trace_summaries (
                trace_id, root_span_name, service_name, conversation_id,
                first_seen_ns, last_seen_ns, span_count, error_count,
                total_input_tokens, total_output_tokens, total_cached_tokens, total_reasoning_tokens
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(trace_id) DO UPDATE SET
                root_span_name = CASE WHEN ?12 = 1 THEN excluded.root_span_name ELSE otel_trace_summaries.root_span_name END,
                conversation_id = COALESCE(otel_trace_summaries.conversation_id, excluded.conversation_id),
                first_seen_ns = MIN(otel_trace_summaries.first_seen_ns, excluded.first_seen_ns),
                last_seen_ns = MAX(otel_trace_summaries.last_seen_ns, excluded.last_seen_ns),
                span_count = otel_trace_summaries.span_count + 1,
                error_count = otel_trace_summaries.error_count + excluded.error_count,
                total_input_tokens = otel_trace_summaries.total_input_tokens + excluded.total_input_tokens,
                total_output_tokens = otel_trace_summaries.total_output_tokens + excluded.total_output_tokens,
                total_cached_tokens = otel_trace_summaries.total_cached_tokens + excluded.total_cached_tokens,
                total_reasoning_tokens = otel_trace_summaries.total_reasoning_tokens + excluded.total_reasoning_tokens",
            params![
                tid_hex,
                span.name,
                span.resource.service_name,
                summary.conversation_id,
                clamp_i64(span.start_time_unix_nano),
                clamp_i64(span.end_time_unix_nano),
                err_flag,
                clamp_i64(summary.usage.input_tokens),
                clamp_i64(summary.usage.output_tokens),
                clamp_i64(cached_total),
                clamp_i64(summary.usage.reasoning_tokens),
                i64::from(is_root),
            ],
        )?;
    }
    Ok(())
}

fn decode_span_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SpanData> {
    let tid_str: String = row.get(0)?;
    let sid_str: String = row.get(1)?;
    let parent_str: Option<String> = row.get(2)?;
    let name: String = row.get(3)?;
    let kind_code: u8 = row.get::<_, i64>(4)? as u8;
    let start_ns = row.get::<_, i64>(5)?.max(0) as u64;
    let end_ns = row.get::<_, i64>(6)?.max(0) as u64;
    let status_code: u8 = row.get::<_, i64>(7)? as u8;
    let err_msg: Option<String> = row.get(8)?;
    let flags_bits: u8 = row.get::<_, i64>(9)? as u8;
    let trace_state: String = row.get(10)?;
    let attrs_json: String = row.get(11)?;
    let events_json: String = row.get(12)?;
    let links_json: String = row.get(13)?;
    let resource_json: String = row.get(14)?;
    let scope_json: String = row.get(15)?;

    let attributes: BTreeMap<String, AttributeValue> =
        serde_json::from_str(&attrs_json).unwrap_or_default();
    let events: Vec<SpanEvent> = serde_json::from_str(&events_json).unwrap_or_default();
    let links: Vec<SpanLink> = serde_json::from_str(&links_json).unwrap_or_default();
    let resource: ResourceDescriptor = serde_json::from_str(&resource_json).unwrap_or_default();
    let scope: InstrumentationScope = serde_json::from_str(&scope_json).unwrap_or_default();

    Ok(SpanData {
        trace_id: TraceId::parse_hex(&tid_str, false).unwrap_or(TraceId::INVALID),
        span_id: SpanId::parse_hex(&sid_str, false).unwrap_or(SpanId::INVALID),
        parent_span_id: parent_str.and_then(|s| SpanId::parse_hex(&s, false).ok()),
        name,
        kind: SpanKind::from_otlp_code(kind_code),
        start_time_unix_nano: start_ns,
        end_time_unix_nano: end_ns,
        attributes,
        events,
        links,
        status: SpanStatus::from_otlp_code(status_code, err_msg),
        trace_flags: TraceFlags::new(flags_bits),
        trace_state,
        resource,
        scope,
        dropped_attributes_count: 0,
        dropped_events_count: 0,
        dropped_links_count: 0,
    })
}

/// `SpanProcessor` persisting every sampled completed `SpanData` into `SqliteSpanStore`.
#[derive(Debug, Clone)]
pub struct SqliteSpanProcessor {
    store: SqliteSpanStore,
}

impl SqliteSpanProcessor {
    pub fn new(store: SqliteSpanStore) -> Self {
        Self { store }
    }
}

impl SpanProcessor for SqliteSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        if span.trace_flags.is_sampled() {
            let _ = self.store.insert_span(span);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        ChatSpanAttributes, GenAiSystem, GenAiTokenUsage, ToolExecutionAttributes,
    };

    #[test]
    fn sqlite_span_store_roundtrips_traces_and_aggregates_model_stats() {
        let store = SqliteSpanStore::open_in_memory().expect("in-memory sqlite");
        let collector = TraceCollector::default();
        collector.add_processor(Arc::new(SqliteSpanProcessor::new(store.clone())));

        let mut chat_attrs = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-sonnet-4");
        chat_attrs.conversation_id = Some("conv-42".to_owned());
        chat_attrs.usage = Some(GenAiTokenUsage::new(1500, 420).with_cache(300, 0));
        let root = collector.start_chat_span(None, &chat_attrs);
        let trace_id = root.trace_id();

        let tool = collector.start_tool_span(
            Some(root.span_context()),
            &ToolExecutionAttributes::new("bash"),
        );
        tool.record_error("ExitCodeError", "command exited with status 1");
        tool.end();
        root.end();

        assert_eq!(store.span_count().unwrap(), 2);
        let assembled = store.load_assembled_trace(trace_id).unwrap();
        assert_eq!(assembled.total_spans, 2);
        assert_eq!(assembled.error_spans, 1);

        let traces = store
            .list_traces(&TraceListFilter {
                errors_only: true,
                conversation_id: Some("conv-42".to_owned()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].total_input_tokens, 1500);

        let models = store.aggregate_model_stats(0, u64::MAX).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "claude-sonnet-4");
    }
}
