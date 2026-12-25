//! Persistent SQLite FinOps Cost Ledger & Time-Bucketed Rollup Store (`SqliteFinOpsStore`).
//!
//! Persists every `AttributedCostEvent` at nano-USD precision alongside materialized
//! hourly cost rollups indexed by `(hour_bucket, user_id, channel_id, workflow_id, model)`
//! for rapid daily/weekly/monthly quota checks and spend analytics.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::observability::attribution::{
    AttributedCostEvent, AttributionDimension, AttributionTags, SpendAggregate,
};
use crate::observability::collector::SpanProcessor;
use crate::observability::cost_calculator::{BillableUsage, FinOpsCostCalculator};
use crate::observability::ids::{SpanId, TraceId};
use crate::observability::semconv::GenAiTokenUsage;
use crate::observability::span::SpanData;

const NS_PER_HOUR: u64 = 3_600 * 1_000_000_000;

const FINOPS_STORE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS finops_cost_events (
    trace_id                    TEXT NOT NULL,
    span_id                     TEXT NOT NULL,
    timestamp_ns                INTEGER NOT NULL,
    hour_bucket                 INTEGER NOT NULL,
    provider                    TEXT NOT NULL,
    model                       TEXT NOT NULL,
    user_id                     TEXT NOT NULL,
    channel_id                  TEXT NOT NULL,
    session_id                  TEXT NOT NULL,
    skill_name                  TEXT NOT NULL,
    workflow_id                 TEXT NOT NULL,
    subagent_name               TEXT NOT NULL,
    input_tokens                INTEGER NOT NULL,
    output_tokens               INTEGER NOT NULL,
    cache_read_tokens           INTEGER NOT NULL,
    cache_write_tokens          INTEGER NOT NULL,
    reasoning_tokens            INTEGER NOT NULL,
    audio_input_tokens          INTEGER NOT NULL,
    audio_output_tokens         INTEGER NOT NULL,
    image_count                 INTEGER NOT NULL,
    total_nano_usd              INTEGER NOT NULL,
    net_cache_savings_nano_usd  INTEGER NOT NULL,
    PRIMARY KEY (trace_id, span_id)
);

CREATE INDEX IF NOT EXISTS idx_finops_events_time ON finops_cost_events(timestamp_ns DESC);
CREATE INDEX IF NOT EXISTS idx_finops_events_user_time ON finops_cost_events(user_id, timestamp_ns DESC);
CREATE INDEX IF NOT EXISTS idx_finops_events_wf_time ON finops_cost_events(workflow_id, timestamp_ns DESC);
CREATE INDEX IF NOT EXISTS idx_finops_events_sess_time ON finops_cost_events(session_id, timestamp_ns DESC);

CREATE TABLE IF NOT EXISTS finops_hourly_rollups (
    hour_bucket                 INTEGER NOT NULL,
    provider                    TEXT NOT NULL,
    model                       TEXT NOT NULL,
    user_id                     TEXT NOT NULL,
    workflow_id                 TEXT NOT NULL,
    call_count                  INTEGER NOT NULL DEFAULT 0,
    input_tokens                INTEGER NOT NULL DEFAULT 0,
    output_tokens               INTEGER NOT NULL DEFAULT 0,
    cached_tokens               INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens            INTEGER NOT NULL DEFAULT 0,
    total_nano_usd              INTEGER NOT NULL DEFAULT 0,
    net_cache_savings_nano_usd  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (hour_bucket, provider, model, user_id, workflow_id)
);
"#;

/// Time-bucketed spend summary row returned by `SqliteFinOpsStore::hourly_spend_series`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HourlySpendPoint {
    pub hour_bucket: u64,
    pub hour_start_unix_nano: u64,
    pub call_count: u64,
    pub total_tokens: u64,
    pub total_nano_usd: u64,
    pub net_cache_savings_nano_usd: i64,
}

/// Persistent SQLite FinOps cost and attribution store.
#[derive(Clone)]
pub struct SqliteFinOpsStore {
    conn: Arc<Mutex<Connection>>,
    calculator: FinOpsCostCalculator,
}

impl fmt::Debug for SqliteFinOpsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteFinOpsStore").finish_non_exhaustive()
    }
}

impl SqliteFinOpsStore {
    pub fn open(path: impl AsRef<Path>, calculator: FinOpsCostCalculator) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        Self::from_connection(conn, calculator)
    }

    pub fn open_in_memory(calculator: FinOpsCostCalculator) -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, calculator)
    }

    fn from_connection(
        conn: Connection,
        calculator: FinOpsCostCalculator,
    ) -> anyhow::Result<Self> {
        conn.execute_batch(FINOPS_STORE_SCHEMA)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            calculator,
        })
    }

    pub fn calculator(&self) -> &FinOpsCostCalculator {
        &self.calculator
    }

    pub fn record_span(&self, span: &SpanData) -> anyhow::Result<Option<AttributedCostEvent>> {
        let Some(cost) = self.calculator.calculate_for_span(span) else {
            return Ok(None);
        };
        let event = AttributedCostEvent {
            trace_id: span.trace_id,
            span_id: span.span_id,
            timestamp_unix_nano: span.end_time_unix_nano,
            tags: AttributionTags::from_span(span),
            usage: BillableUsage::from_span(span),
            cost,
        };
        self.insert_event(&event)?;
        Ok(Some(event))
    }

    pub fn insert_event(&self, event: &AttributedCostEvent) -> anyhow::Result<()> {
        self.insert_batch(std::slice::from_ref(event))
    }

    pub fn insert_batch(&self, events: &[AttributedCostEvent]) -> anyhow::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for ev in events {
            let hour_bucket = ev.timestamp_unix_nano / NS_PER_HOUR;
            let user = ev.tags.user.as_deref().unwrap_or("unattributed");
            let channel = ev.tags.channel.as_deref().unwrap_or("unattributed");
            let session = ev.tags.session.as_deref().unwrap_or("unattributed");
            let skill = ev.tags.skill.as_deref().unwrap_or("unattributed");
            let workflow = ev.tags.workflow.as_deref().unwrap_or("unattributed");
            let subagent = ev.tags.subagent.as_deref().unwrap_or("unattributed");

            let inserted = tx.execute(
                "INSERT OR IGNORE INTO finops_cost_events (
                    trace_id, span_id, timestamp_ns, hour_bucket, provider, model,
                    user_id, channel_id, session_id, skill_name, workflow_id, subagent_name,
                    input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                    reasoning_tokens, audio_input_tokens, audio_output_tokens, image_count,
                    total_nano_usd, net_cache_savings_nano_usd
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                           ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
                params![
                    ev.trace_id.to_hex(),
                    ev.span_id.to_hex(),
                    to_i64(ev.timestamp_unix_nano),
                    to_i64(hour_bucket),
                    ev.cost.provider,
                    ev.cost.resolved_model,
                    user,
                    channel,
                    session,
                    skill,
                    workflow,
                    subagent,
                    to_i64(ev.usage.tokens.input_tokens),
                    to_i64(ev.usage.tokens.output_tokens),
                    to_i64(ev.usage.tokens.cache_read_input_tokens),
                    to_i64(ev.usage.tokens.cache_creation_input_tokens),
                    to_i64(ev.usage.tokens.reasoning_tokens),
                    to_i64(ev.usage.audio_input_tokens),
                    to_i64(ev.usage.audio_output_tokens),
                    to_i64(ev.usage.image_count),
                    to_i64(ev.cost.total_nano_usd),
                    ev.cost.net_cache_savings_nano_usd,
                ],
            )?;

            if inserted > 0 {
                let cached = ev
                    .usage
                    .tokens
                    .cache_read_input_tokens
                    .saturating_add(ev.usage.tokens.cache_creation_input_tokens);
                tx.execute(
                    "INSERT INTO finops_hourly_rollups (
                        hour_bucket, provider, model, user_id, workflow_id,
                        call_count, input_tokens, output_tokens, cached_tokens,
                        reasoning_tokens, total_nano_usd, net_cache_savings_nano_usd
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(hour_bucket, provider, model, user_id, workflow_id) DO UPDATE SET
                        call_count = finops_hourly_rollups.call_count + 1,
                        input_tokens = finops_hourly_rollups.input_tokens + excluded.input_tokens,
                        output_tokens = finops_hourly_rollups.output_tokens + excluded.output_tokens,
                        cached_tokens = finops_hourly_rollups.cached_tokens + excluded.cached_tokens,
                        reasoning_tokens = finops_hourly_rollups.reasoning_tokens + excluded.reasoning_tokens,
                        total_nano_usd = finops_hourly_rollups.total_nano_usd + excluded.total_nano_usd,
                        net_cache_savings_nano_usd = finops_hourly_rollups.net_cache_savings_nano_usd + excluded.net_cache_savings_nano_usd",
                    params![
                        to_i64(hour_bucket),
                        ev.cost.provider,
                        ev.cost.resolved_model,
                        user,
                        workflow,
                        to_i64(ev.usage.tokens.input_tokens),
                        to_i64(ev.usage.tokens.output_tokens),
                        to_i64(cached),
                        to_i64(ev.usage.tokens.reasoning_tokens),
                        to_i64(ev.cost.total_nano_usd),
                        ev.cost.net_cache_savings_nano_usd,
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Query spend breakdown grouped by any `AttributionDimension` within `[since_ns, until_ns]`.
    pub fn query_spend_by_dimension(
        &self,
        dimension: AttributionDimension,
        since_ns: u64,
        until_ns: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, SpendAggregate)>> {
        let col = match dimension {
            AttributionDimension::User => "user_id",
            AttributionDimension::Channel => "channel_id",
            AttributionDimension::Session => "session_id",
            AttributionDimension::Skill => "skill_name",
            AttributionDimension::Workflow => "workflow_id",
            AttributionDimension::Subagent => "subagent_name",
            AttributionDimension::Provider => "provider",
            AttributionDimension::Model => "model",
        };
        let sql = format!(
            "SELECT {col}, COUNT(*),
                    COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0),
                    COALESCE(SUM(reasoning_tokens), 0), COALESCE(SUM(audio_input_tokens), 0),
                    COALESCE(SUM(audio_output_tokens), 0), COALESCE(SUM(image_count), 0),
                    COALESCE(SUM(total_nano_usd), 0), COALESCE(SUM(net_cache_savings_nano_usd), 0)
             FROM finops_cost_events
             WHERE timestamp_ns >= ?1 AND timestamp_ns <= ?2
             GROUP BY {col}
             ORDER BY SUM(total_nano_usd) DESC
             LIMIT ?3"
        );
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map(
            params![to_i64(since_ns), to_i64(until_ns), limit.max(1) as i64],
            |r| {
                let key: String = r.get(0)?;
                let agg = SpendAggregate {
                    call_count: r.get::<_, i64>(1)?.max(0) as u64,
                    tokens: GenAiTokenUsage {
                        input_tokens: r.get::<_, i64>(2)?.max(0) as u64,
                        output_tokens: r.get::<_, i64>(3)?.max(0) as u64,
                        cache_read_input_tokens: r.get::<_, i64>(4)?.max(0) as u64,
                        cache_creation_input_tokens: r.get::<_, i64>(5)?.max(0) as u64,
                        reasoning_tokens: r.get::<_, i64>(6)?.max(0) as u64,
                    },
                    audio_input_tokens: r.get::<_, i64>(7)?.max(0) as u64,
                    audio_output_tokens: r.get::<_, i64>(8)?.max(0) as u64,
                    image_count: r.get::<_, i64>(9)?.max(0) as u64,
                    total_nano_usd: r.get::<_, i64>(10)?.max(0) as u64,
                    net_cache_savings_nano_usd: r.get(11)?,
                };
                Ok((key, agg))
            },
        )?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    /// Query total spend in nano-USD within `[since_ns, until_ns]` with optional user/workflow filter.
    pub fn total_spend_window_nano_usd(
        &self,
        since_ns: u64,
        until_ns: u64,
        user_id: Option<&str>,
        workflow_id: Option<&str>,
    ) -> anyhow::Result<u64> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let sum: i64 = guard.query_row(
            "SELECT COALESCE(SUM(total_nano_usd), 0)
             FROM finops_cost_events
             WHERE timestamp_ns >= ?1 AND timestamp_ns <= ?2
               AND (?3 IS NULL OR user_id = ?3)
               AND (?4 IS NULL OR workflow_id = ?4)",
            params![to_i64(since_ns), to_i64(until_ns), user_id, workflow_id],
            |r| r.get(0),
        )?;
        Ok(sum.max(0) as u64)
    }

    pub fn hourly_spend_series(
        &self,
        since_hour_bucket: u64,
        until_hour_bucket: u64,
    ) -> anyhow::Result<Vec<HourlySpendPoint>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT hour_bucket, COALESCE(SUM(call_count), 0),
                    COALESCE(SUM(input_tokens + output_tokens + cached_tokens), 0),
                    COALESCE(SUM(total_nano_usd), 0),
                    COALESCE(SUM(net_cache_savings_nano_usd), 0)
             FROM finops_hourly_rollups
             WHERE hour_bucket >= ?1 AND hour_bucket <= ?2
             GROUP BY hour_bucket ORDER BY hour_bucket ASC",
        )?;
        let rows = stmt.query_map(
            params![to_i64(since_hour_bucket), to_i64(until_hour_bucket)],
            |r| {
                let hb = r.get::<_, i64>(0)?.max(0) as u64;
                Ok(HourlySpendPoint {
                    hour_bucket: hb,
                    hour_start_unix_nano: hb.saturating_mul(NS_PER_HOUR),
                    call_count: r.get::<_, i64>(1)?.max(0) as u64,
                    total_tokens: r.get::<_, i64>(2)?.max(0) as u64,
                    total_nano_usd: r.get::<_, i64>(3)?.max(0) as u64,
                    net_cache_savings_nano_usd: r.get(4)?,
                })
            },
        )?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn trace_total_cost_nano_usd(&self, trace_id: TraceId) -> anyhow::Result<u64> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let sum: i64 = guard.query_row(
            "SELECT COALESCE(SUM(total_nano_usd), 0) FROM finops_cost_events WHERE trace_id = ?1",
            params![trace_id.to_hex()],
            |r| r.get(0),
        )?;
        Ok(sum.max(0) as u64)
    }

    pub fn span_cost_nano_usd(&self, trace_id: TraceId, span_id: SpanId) -> anyhow::Result<Option<u64>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT total_nano_usd FROM finops_cost_events WHERE trace_id = ?1 AND span_id = ?2",
        )?;
        let mut rows = stmt.query(params![trace_id.to_hex(), span_id.to_hex()])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get::<_, i64>(0)?.max(0) as u64))
        } else {
            Ok(None)
        }
    }
}

fn to_i64(val: u64) -> i64 {
    i64::try_from(val).unwrap_or(i64::MAX)
}

/// `SpanProcessor` persisting FinOps cost events into `SqliteFinOpsStore`.
#[derive(Debug, Clone)]
pub struct FinOpsStoreSpanProcessor {
    store: SqliteFinOpsStore,
}

impl FinOpsStoreSpanProcessor {
    pub fn new(store: SqliteFinOpsStore) -> Self {
        Self { store }
    }
}

impl SpanProcessor for FinOpsStoreSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        if span.trace_flags.is_sampled() {
            let _ = self.store.record_span(span);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        ChatSpanAttributes, GEN_AI_USER_ID, GEN_AI_WORKFLOW_ID, GenAiSystem,
    };

    #[test]
    fn sqlite_finops_store_persists_events_and_hourly_rollups() {
        let store = SqliteFinOpsStore::open_in_memory(FinOpsCostCalculator::default()).unwrap();
        let collector = TraceCollector::default();
        collector.add_processor(Arc::new(FinOpsStoreSpanProcessor::new(store.clone())));

        let mut chat = ChatSpanAttributes::new(GenAiSystem::OpenAi, "gpt-4.1");
        chat.usage = Some(GenAiTokenUsage::new(10_000, 2_500));
        let span = collector.start_chat_span(None, &chat);
        span.set_attribute(GEN_AI_USER_ID, "bob");
        span.set_attribute(GEN_AI_WORKFLOW_ID, "nightly_digest");
        let tid = span.trace_id();
        span.end();

        let total = store.trace_total_cost_nano_usd(tid).unwrap();
        assert_eq!(total, 40_000_000); // 10k*$2/M ($0.02) + 2.5k*$8/M ($0.02) = $0.04 = 40M nano-USD
        let by_wf = store
            .query_spend_by_dimension(AttributionDimension::Workflow, 0, u64::MAX, 5)
            .unwrap();
        assert_eq!(by_wf[0].0, "nightly_digest");
        assert!(!store.hourly_spend_series(0, u64::MAX / NS_PER_HOUR).unwrap().is_empty());
    }
}
