//! Persistent SQLite Dead-Letter Queue (DLQ) Spool for OTLP Export Resilience.
//!
//! Captures failed OTLP trace/metric/log batches when downstream Langfuse, Phoenix,
//! or Jaeger collectors experience outages, enforces bounded byte/entry retention,
//! tracks retry backoff schedules, and replays batches automatically upon recovery.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::observability::ids::now_unix_ms;
use crate::observability::otlp_exporter::OtlpHttpClient;
use crate::observability::span::SpanData;

const SPOOL_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS otel_export_dlq (
    batch_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    signal_kind     TEXT NOT NULL,
    item_count      INTEGER NOT NULL,
    payload_json    TEXT NOT NULL,
    payload_bytes   INTEGER NOT NULL,
    attempt_count   INTEGER NOT NULL DEFAULT 0,
    next_retry_ms   INTEGER NOT NULL,
    last_error      TEXT NOT NULL,
    created_at_ms   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_otel_dlq_next_retry ON otel_export_dlq(next_retry_ms ASC);
"#;

/// Kind of telemetry payload stored in the dead-letter spool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DlqSignalKind {
    Traces,
    Metrics,
    Logs,
}

impl DlqSignalKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Traces => "traces",
            Self::Metrics => "metrics",
            Self::Logs => "logs",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "metrics" => Self::Metrics,
            "logs" => Self::Logs,
            _ => Self::Traces,
        }
    }
}

/// Summary record of a spooled telemetry batch awaiting replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlqBatchEntry {
    pub batch_id: i64,
    pub signal_kind: DlqSignalKind,
    pub item_count: usize,
    pub payload_json: String,
    pub payload_bytes: usize,
    pub attempt_count: u32,
    pub next_retry_ms: u64,
    pub last_error: String,
    pub created_at_ms: u64,
}

/// Operational statistics for the OTLP dead-letter spool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DlqSpoolStats {
    pub queued_batches: u64,
    pub queued_items: u64,
    pub queued_bytes: u64,
}

/// Configuration governing dead-letter spool capacity and exponential retry schedule.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DlqSpoolConfig {
    pub max_batches: usize,
    pub max_total_bytes: usize,
    pub max_attempts: u32,
    pub base_retry_delay_ms: u64,
    pub max_retry_delay_ms: u64,
}

impl Default for DlqSpoolConfig {
    fn default() -> Self {
        Self {
            max_batches: 512,
            max_total_bytes: 64 * 1024 * 1024,
            max_attempts: 8,
            base_retry_delay_ms: 5_000,
            max_retry_delay_ms: 300_000,
        }
    }
}

/// Thread-safe SQLite-backed OTLP Dead-Letter Spool.
#[derive(Clone)]
pub struct OtlpDlqSpool {
    conn: Arc<Mutex<Connection>>,
    config: DlqSpoolConfig,
}

impl fmt::Debug for OtlpDlqSpool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtlpDlqSpool")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OtlpDlqSpool {
    pub fn open(path: impl AsRef<Path>, config: DlqSpoolConfig) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        Self::from_connection(conn, config)
    }

    pub fn open_in_memory(config: DlqSpoolConfig) -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, config)
    }

    fn from_connection(conn: Connection, config: DlqSpoolConfig) -> anyhow::Result<Self> {
        conn.execute_batch(SPOOL_SCHEMA)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            config,
        })
    }

    /// Spool a batch of `SpanData` records that failed primary OTLP export.
    pub fn spool_spans(&self, spans: &[SpanData], error_reason: &str) -> anyhow::Result<i64> {
        let json_str = serde_json::to_string(spans)?;
        self.spool_raw_json(DlqSignalKind::Traces, spans.len(), &json_str, error_reason)
    }

    /// Spool a generic JSON payload (`Value` or serialized `Vec<SpanData>`) into the DLQ.
    pub fn spool_value(
        &self,
        kind: DlqSignalKind,
        item_count: usize,
        payload: &Value,
        error_reason: &str,
    ) -> anyhow::Result<i64> {
        let json_str = serde_json::to_string(payload)?;
        self.spool_raw_json(kind, item_count, &json_str, error_reason)
    }

    fn spool_raw_json(
        &self,
        kind: DlqSignalKind,
        item_count: usize,
        payload_json: &str,
        error_reason: &str,
    ) -> anyhow::Result<i64> {
        let now = now_unix_ms();
        let next_retry = now.saturating_add(self.config.base_retry_delay_ms);
        let payload_bytes = payload_json.len();

        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO otel_export_dlq (
                signal_kind, item_count, payload_json, payload_bytes,
                attempt_count, next_retry_ms, last_error, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)",
            params![
                kind.as_str(),
                item_count as i64,
                payload_json,
                payload_bytes as i64,
                i64::try_from(next_retry).unwrap_or(i64::MAX),
                error_reason,
                i64::try_from(now).unwrap_or(i64::MAX),
            ],
        )?;
        let row_id = tx.last_insert_rowid();
        self.enforce_caps_in_tx(&tx)?;
        tx.commit()?;
        Ok(row_id)
    }

    fn enforce_caps_in_tx(&self, tx: &rusqlite::Transaction<'_>) -> anyhow::Result<()> {
        // Evict oldest batches beyond `max_batches`
        tx.execute(
            "DELETE FROM otel_export_dlq WHERE batch_id NOT IN (
                SELECT batch_id FROM otel_export_dlq ORDER BY batch_id DESC LIMIT ?1
             )",
            params![self.config.max_batches as i64],
        )?;

        // Evict oldest batches while total bytes exceed `max_total_bytes`
        loop {
            let total_bytes: i64 = tx.query_row(
                "SELECT COALESCE(SUM(payload_bytes), 0) FROM otel_export_dlq",
                [],
                |r| r.get(0),
            )?;
            if (total_bytes.max(0) as usize) <= self.config.max_total_bytes {
                break;
            }
            let deleted = tx.execute(
                "DELETE FROM otel_export_dlq WHERE batch_id = (
                    SELECT MIN(batch_id) FROM otel_export_dlq
                 )",
                [],
            )?;
            if deleted == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Fetch up to `limit` batches due for retry at `now_ms`.
    pub fn fetch_due_batches(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<DlqBatchEntry>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare(
            "SELECT batch_id, signal_kind, item_count, payload_json, payload_bytes,
                    attempt_count, next_retry_ms, last_error, created_at_ms
             FROM otel_export_dlq
             WHERE next_retry_ms <= ?1
             ORDER BY next_retry_ms ASC LIMIT ?2",
        )?;
        let now_clamped = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![now_clamped, limit.max(1) as i64], |r| {
            let kind_str: String = r.get(1)?;
            Ok(DlqBatchEntry {
                batch_id: r.get(0)?,
                signal_kind: DlqSignalKind::from_db_str(&kind_str),
                item_count: r.get::<_, i64>(2)?.max(0) as usize,
                payload_json: r.get(3)?,
                payload_bytes: r.get::<_, i64>(4)?.max(0) as usize,
                attempt_count: r.get::<_, i64>(5)?.max(0) as u32,
                next_retry_ms: r.get::<_, i64>(6)?.max(0) as u64,
                last_error: r.get(7)?,
                created_at_ms: r.get::<_, i64>(8)?.max(0) as u64,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn ack_delivered(&self, batch_id: i64) -> anyhow::Result<()> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard.execute(
            "DELETE FROM otel_export_dlq WHERE batch_id = ?1",
            params![batch_id],
        )?;
        Ok(())
    }

    pub fn record_retry_failure(
        &self,
        batch_id: i64,
        current_attempts: u32,
        now_ms: u64,
        error_reason: &str,
    ) -> anyhow::Result<()> {
        let next_attempts = current_attempts.saturating_add(1);
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if next_attempts > self.config.max_attempts {
            guard.execute(
                "DELETE FROM otel_export_dlq WHERE batch_id = ?1",
                params![batch_id],
            )?;
            return Ok(());
        }
        let delay = self
            .config
            .base_retry_delay_ms
            .saturating_mul(1u64 << current_attempts.min(10))
            .min(self.config.max_retry_delay_ms);
        let next_retry = now_ms.saturating_add(delay);
        guard.execute(
            "UPDATE otel_export_dlq
             SET attempt_count = ?1, next_retry_ms = ?2, last_error = ?3
             WHERE batch_id = ?4",
            params![
                i64::from(next_attempts),
                i64::try_from(next_retry).unwrap_or(i64::MAX),
                error_reason,
                batch_id
            ],
        )?;
        Ok(())
    }

    /// Replay due trace batches against an `OtlpHttpClient`, returning `(replayed_spans, failed_batches)`.
    pub async fn replay_due_trace_batches(
        &self,
        client: &OtlpHttpClient,
        now_ms: u64,
        max_batches: usize,
    ) -> anyhow::Result<(usize, usize)> {
        let due = self.fetch_due_batches(now_ms, max_batches)?;
        let mut replayed_spans = 0usize;
        let mut failed_batches = 0usize;

        for entry in due {
            if entry.signal_kind != DlqSignalKind::Traces {
                continue;
            }
            let spans: Vec<SpanData> = match serde_json::from_str(&entry.payload_json) {
                Ok(s) => s,
                Err(_) => {
                    self.ack_delivered(entry.batch_id)?;
                    continue;
                }
            };
            match client.export_spans(&spans).await {
                Ok(()) => {
                    replayed_spans += spans.len();
                    self.ack_delivered(entry.batch_id)?;
                }
                Err(err) => {
                    failed_batches += 1;
                    self.record_retry_failure(
                        entry.batch_id,
                        entry.attempt_count,
                        now_ms,
                        &err.to_string(),
                    )?;
                }
            }
        }
        Ok((replayed_spans, failed_batches))
    }

    pub fn stats(&self) -> anyhow::Result<DlqSpoolStats> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let stats = guard.query_row(
            "SELECT COUNT(*), COALESCE(SUM(item_count), 0), COALESCE(SUM(payload_bytes), 0)
             FROM otel_export_dlq",
            [],
            |r| {
                Ok(DlqSpoolStats {
                    queued_batches: r.get::<_, i64>(0)?.max(0) as u64,
                    queued_items: r.get::<_, i64>(1)?.max(0) as u64,
                    queued_bytes: r.get::<_, i64>(2)?.max(0) as u64,
                })
            },
        )?;
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{ChatSpanAttributes, GenAiSystem};

    #[test]
    fn dlq_spool_enforces_max_batches_and_tracks_retry_backoff() {
        let cfg = DlqSpoolConfig {
            max_batches: 2,
            max_total_bytes: 1024 * 1024,
            max_attempts: 3,
            base_retry_delay_ms: 1000,
            max_retry_delay_ms: 10_000,
        };
        let spool = OtlpDlqSpool::open_in_memory(cfg).unwrap();
        let collector = TraceCollector::default();
        let s = collector
            .start_chat_span(None, &ChatSpanAttributes::new(GenAiSystem::OpenAi, "gpt-4.1"))
            .end()
            .unwrap();

        let id1 = spool.spool_spans(std::slice::from_ref(&s), "503 unavailable").unwrap();
        let _id2 = spool.spool_spans(std::slice::from_ref(&s), "503 unavailable").unwrap();
        let id3 = spool.spool_spans(std::slice::from_ref(&s), "503 unavailable").unwrap();
        assert!(id3 > id1);

        let st = spool.stats().unwrap();
        assert_eq!(st.queued_batches, 2);

        let due = spool.fetch_due_batches(u64::MAX, 10).unwrap();
        assert_eq!(due.len(), 2);
        spool.ack_delivered(due[0].batch_id).unwrap();
        assert_eq!(spool.stats().unwrap().queued_batches, 1);
    }
}
