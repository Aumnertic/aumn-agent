//! Durable SQLite Transactional Offline Outbox Queue & Idempotent Replay Store
//! for `aumn-agent` -> `{aumn-cal, aumn-hub}` mutations.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::trace::{CausalTraceContext, TrilogyServiceId};

const OUTBOX_QUEUE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS trilogy_federation_outbox (
    outbox_id           TEXT PRIMARY KEY,
    idempotency_key     TEXT NOT NULL UNIQUE,
    target_service      TEXT NOT NULL,
    http_method         TEXT NOT NULL,
    endpoint_path       TEXT NOT NULL,
    operation_kind      TEXT NOT NULL,
    payload_json        TEXT,
    trace_json          TEXT NOT NULL,
    depends_on_id       TEXT,
    priority            INTEGER NOT NULL DEFAULT 50,
    status              TEXT NOT NULL DEFAULT 'pending'
                          CHECK (status IN ('pending', 'leased', 'delivered', 'dead_letter')),
    attempt_count       INTEGER NOT NULL DEFAULT 0,
    max_attempts        INTEGER NOT NULL DEFAULT 8,
    next_attempt_at_ms  INTEGER NOT NULL,
    lease_owner         TEXT,
    lease_until_ms      INTEGER NOT NULL DEFAULT 0,
    last_http_status    INTEGER,
    last_error          TEXT,
    response_json       TEXT,
    created_at_ms       INTEGER NOT NULL,
    updated_at_ms       INTEGER NOT NULL,
    delivered_at_ms     INTEGER
);
CREATE INDEX IF NOT EXISTS idx_trilogy_outbox_due
    ON trilogy_federation_outbox(status, target_service, next_attempt_at_ms ASC, priority DESC, created_at_ms ASC);
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxEntryStatus {
    Pending,
    Leased,
    Delivered,
    DeadLetter,
}

impl OutboxEntryStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Leased => "leased",
            Self::Delivered => "delivered",
            Self::DeadLetter => "dead_letter",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "leased" => Self::Leased,
            "delivered" => Self::Delivered,
            "dead_letter" => Self::DeadLetter,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewOutboxMutation {
    pub idempotency_key: Option<String>,
    pub target_service: TrilogyServiceId,
    pub http_method: String,
    pub endpoint_path: String,
    pub operation_kind: String,
    pub payload: Option<Value>,
    pub trace: CausalTraceContext,
    pub depends_on_id: Option<String>,
    pub priority: i32,
    pub max_attempts: u32,
}

impl NewOutboxMutation {
    pub fn effective_idempotency_key(&self) -> String {
        if let Some(k) = self.idempotency_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return k.to_owned();
        }
        let mut h = Sha256::new();
        for part in [
            self.target_service.as_str(),
            &self.http_method.trim().to_ascii_uppercase(),
            self.endpoint_path.trim(),
            self.operation_kind.trim(),
        ] {
            h.update(part.as_bytes());
            h.update(b"|");
        }
        if let Some(body) = &self.payload {
            h.update(body.to_string().as_bytes());
        }
        let hex = format!("{:x}", h.finalize());
        format!("trilogy_{}", &hex[..40])
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxMutationRecord {
    pub outbox_id: String,
    pub idempotency_key: String,
    pub target_service: TrilogyServiceId,
    pub http_method: String,
    pub endpoint_path: String,
    pub operation_kind: String,
    pub payload: Option<Value>,
    pub trace: CausalTraceContext,
    pub depends_on_id: Option<String>,
    pub priority: i32,
    pub status: OutboxEntryStatus,
    pub attempt_count: u32,
    pub max_attempts: u32,
    pub next_attempt_at_ms: i64,
    pub lease_owner: Option<String>,
    pub lease_until_ms: i64,
    pub last_http_status: Option<u16>,
    pub last_error: Option<String>,
    pub response_json: Option<Value>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub delivered_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxQueueSummary {
    pub pending_cal: usize,
    pub pending_hub: usize,
    pub leased_count: usize,
    pub delivered_count: usize,
    pub dead_letter_count: usize,
    pub oldest_pending_created_at_ms: Option<i64>,
}

impl OutboxQueueSummary {
    pub const fn total_backlog(&self) -> usize {
        self.pending_cal + self.pending_hub + self.leased_count
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnqueueReceipt {
    pub record: OutboxMutationRecord,
    pub deduplicated: bool,
}

#[derive(Clone)]
pub struct FederationOutboxStore {
    conn: Arc<Mutex<Connection>>,
    base_retry_ms: i64,
    max_retry_ms: i64,
}

impl FederationOutboxStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path.as_ref())?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5_000)?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    pub fn from_connection(conn: Connection) -> Result<Self> {
        conn.execute_batch(OUTBOX_QUEUE_SCHEMA_SQL).context("init trilogy_federation_outbox schema")?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), base_retry_ms: 2_500, max_retry_ms: 300_000 })
    }

    pub fn with_retry_bounds(mut self, base_retry_ms: i64, max_retry_ms: i64) -> Self {
        self.base_retry_ms = base_retry_ms.clamp(250, 60_000);
        self.max_retry_ms = max_retry_ms.max(self.base_retry_ms).min(3_600_000);
        self
    }

    pub fn enqueue(&self, spec: &NewOutboxMutation, now_ms: i64) -> Result<EnqueueReceipt> {
        let method = spec.http_method.trim().to_ascii_uppercase();
        ensure!(matches!(method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE"), "unsupported write method `{method}`");
        ensure!(spec.endpoint_path.starts_with('/'), "endpoint_path must start with `/`");

        let idem_key = spec.effective_idempotency_key();
        let outbox_id = format!("fobx_{}", Uuid::now_v7().simple());
        let payload_str = spec.payload.as_ref().map(serde_json::to_string).transpose()?;
        let trace_str = serde_json::to_string(&spec.trace)?;

        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction()?;
        if let Some(dep_id) = spec.depends_on_id.as_deref() {
            let exists: Option<String> = tx
                .query_row("SELECT outbox_id FROM trilogy_federation_outbox WHERE outbox_id = ?1", [dep_id], |r| r.get(0))
                .optional()?;
            ensure!(exists.is_some(), "depends_on_id `{dep_id}` does not exist");
        }
        let inserted = tx.execute(
            "INSERT INTO trilogy_federation_outbox (
                outbox_id, idempotency_key, target_service, http_method, endpoint_path,
                operation_kind, payload_json, trace_json, depends_on_id, priority,
                status, attempt_count, max_attempts, next_attempt_at_ms, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', 0, ?11, ?12, ?12, ?12)
             ON CONFLICT(idempotency_key) DO NOTHING",
            params![
                outbox_id,
                idem_key,
                spec.target_service.as_str(),
                method,
                spec.endpoint_path.trim(),
                spec.operation_kind.trim(),
                payload_str,
                trace_str,
                spec.depends_on_id,
                spec.priority.clamp(0, 100),
                spec.max_attempts.clamp(1, 32) as i64,
                now_ms,
            ],
        )?;
        let record = tx.query_row("SELECT * FROM trilogy_federation_outbox WHERE idempotency_key = ?1", [&idem_key], decode_outbox_row)?;
        tx.commit()?;
        Ok(EnqueueReceipt { record, deduplicated: inserted == 0 })
    }

    pub fn claim_due_batch(
        &self,
        target_service: Option<TrilogyServiceId>,
        worker_id: &str,
        lease_ttl_ms: i64,
        batch_limit: usize,
        now_ms: i64,
    ) -> Result<Vec<OutboxMutationRecord>> {
        ensure!(!worker_id.trim().is_empty(), "worker_id required");
        let lease_until = now_ms.saturating_add(lease_ttl_ms.clamp(1_000, 300_000));
        let lim = batch_limit.clamp(1, 100) as i64;
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction()?;

        tx.execute(
            "UPDATE trilogy_federation_outbox SET status='pending', lease_owner=NULL, lease_until_ms=0, updated_at_ms=?1
             WHERE status='leased' AND lease_until_ms <= ?1",
            [now_ms],
        )?;

        let ids: Vec<String> = if let Some(svc) = target_service {
            tx.prepare_cached(
                "SELECT o.outbox_id FROM trilogy_federation_outbox o
                 LEFT JOIN trilogy_federation_outbox dep ON dep.outbox_id = o.depends_on_id
                 WHERE o.status='pending' AND o.target_service=?1 AND o.next_attempt_at_ms <= ?2
                   AND (o.depends_on_id IS NULL OR dep.status='delivered')
                 ORDER BY o.priority DESC, o.created_at_ms ASC LIMIT ?3",
            )?
            .query_map(params![svc.as_str(), now_ms, lim], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            tx.prepare_cached(
                "SELECT o.outbox_id FROM trilogy_federation_outbox o
                 LEFT JOIN trilogy_federation_outbox dep ON dep.outbox_id = o.depends_on_id
                 WHERE o.status='pending' AND o.next_attempt_at_ms <= ?1
                   AND (o.depends_on_id IS NULL OR dep.status='delivered')
                 ORDER BY o.priority DESC, o.created_at_ms ASC LIMIT ?2",
            )?
            .query_map(params![now_ms, lim], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut claimed = Vec::with_capacity(ids.len());
        for id in ids {
            tx.execute(
                "UPDATE trilogy_federation_outbox SET status='leased', lease_owner=?2, lease_until_ms=?3, updated_at_ms=?4 WHERE outbox_id=?1 AND status='pending'",
                params![id, worker_id, lease_until, now_ms],
            )?;
            claimed.push(tx.query_row("SELECT * FROM trilogy_federation_outbox WHERE outbox_id=?1", [&id], decode_outbox_row)?);
        }
        tx.commit()?;
        Ok(claimed)
    }

    pub fn mark_delivered(&self, outbox_id: &str, http_status: u16, response: Option<&Value>, now_ms: i64) -> Result<()> {
        let resp_str = response.map(serde_json::to_string).transpose()?;
        let updated = self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "UPDATE trilogy_federation_outbox
             SET status='delivered', attempt_count=attempt_count+1, lease_owner=NULL, lease_until_ms=0,
                 last_http_status=?2, last_error=NULL, response_json=?3, updated_at_ms=?4, delivered_at_ms=?4
             WHERE outbox_id=?1",
            params![outbox_id, i64::from(http_status), resp_str, now_ms],
        )?;
        ensure!(updated == 1, "outbox_id `{outbox_id}` not found");
        Ok(())
    }

    pub fn mark_attempt_failed(
        &self,
        outbox_id: &str,
        http_status: Option<u16>,
        error_message: &str,
        permanent_rejection: bool,
        now_ms: i64,
    ) -> Result<OutboxEntryStatus> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction()?;
        let Some((prev, max_att)): Option<(i64, i64)> = tx
            .query_row(
                "SELECT attempt_count, max_attempts FROM trilogy_federation_outbox WHERE outbox_id=?1",
                [outbox_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        else {
            bail!("outbox_id `{outbox_id}` not found");
        };
        let next_att = prev.saturating_add(1);
        let next_st = if permanent_rejection || next_att >= max_att {
            OutboxEntryStatus::DeadLetter
        } else {
            OutboxEntryStatus::Pending
        };
        let backoff = self.base_retry_ms.saturating_mul(1_i64 << (next_att.saturating_sub(1)).clamp(0, 10)).min(self.max_retry_ms);
        tx.execute(
            "UPDATE trilogy_federation_outbox
             SET status=?2, attempt_count=?3, next_attempt_at_ms=?4, lease_owner=NULL, lease_until_ms=0,
                 last_http_status=?5, last_error=?6, updated_at_ms=?7
             WHERE outbox_id=?1",
            params![outbox_id, next_st.as_str(), next_att, now_ms.saturating_add(backoff), http_status.map(i64::from), error_message, now_ms],
        )?;
        tx.commit()?;
        Ok(next_st)
    }

    pub fn requeue_dead_letters(&self, outbox_id: Option<&str>, target_service: Option<TrilogyServiceId>, now_ms: i64) -> Result<usize> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let n = match (outbox_id, target_service) {
            (Some(id), _) => guard.execute(
                "UPDATE trilogy_federation_outbox SET status='pending', attempt_count=0, next_attempt_at_ms=?2, last_error=NULL, updated_at_ms=?2 WHERE outbox_id=?1 AND status='dead_letter'",
                params![id, now_ms],
            )?,
            (None, Some(svc)) => guard.execute(
                "UPDATE trilogy_federation_outbox SET status='pending', attempt_count=0, next_attempt_at_ms=?2, last_error=NULL, updated_at_ms=?2 WHERE target_service=?1 AND status='dead_letter'",
                params![svc.as_str(), now_ms],
            )?,
            (None, None) => guard.execute(
                "UPDATE trilogy_federation_outbox SET status='pending', attempt_count=0, next_attempt_at_ms=?1, last_error=NULL, updated_at_ms=?1 WHERE status='dead_letter'",
                params![now_ms],
            )?,
        };
        Ok(n)
    }

    pub fn purge_delivered_before(&self, older_than_ms: i64) -> Result<usize> {
        Ok(self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "DELETE FROM trilogy_federation_outbox
             WHERE status='delivered' AND delivered_at_ms IS NOT NULL AND delivered_at_ms < ?1
               AND outbox_id NOT IN (SELECT depends_on_id FROM trilogy_federation_outbox WHERE depends_on_id IS NOT NULL AND status != 'delivered')",
            [older_than_ms],
        )?)
    }

    pub fn get_entry(&self, outbox_id: &str) -> Result<Option<OutboxMutationRecord>> {
        self.conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query_row("SELECT * FROM trilogy_federation_outbox WHERE outbox_id=?1", [outbox_id], decode_outbox_row)
            .optional()
            .context("query trilogy_federation_outbox")
    }

    pub fn list_by_status(&self, status: OutboxEntryStatus, limit: usize) -> Result<Vec<OutboxMutationRecord>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare_cached(
            "SELECT * FROM trilogy_federation_outbox WHERE status=?1 ORDER BY priority DESC, created_at_ms ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![status.as_str(), limit.clamp(1, 200) as i64], decode_outbox_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn summary(&self) -> Result<OutboxQueueSummary> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut sum = OutboxQueueSummary::default();
        let mut stmt = guard.prepare_cached(
            "SELECT status, target_service, COUNT(*), MIN(created_at_ms) FROM trilogy_federation_outbox GROUP BY status, target_service",
        )?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?)))? {
            let (st, svc, count, min_created) = row?;
            let c = count.max(0) as usize;
            match st.as_str() {
                "pending" => {
                    if svc == TrilogyServiceId::AumnCal.as_str() { sum.pending_cal += c; } else { sum.pending_hub += c; }
                    if let Some(ts) = min_created {
                        sum.oldest_pending_created_at_ms = Some(sum.oldest_pending_created_at_ms.map_or(ts, |p| p.min(ts)));
                    }
                }
                "leased" => sum.leased_count += c,
                "delivered" => sum.delivered_count += c,
                "dead_letter" => sum.dead_letter_count += c,
                _ => {}
            }
        }
        Ok(sum)
    }
}

fn decode_outbox_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxMutationRecord> {
    let svc_raw: String = r.get("target_service")?;
    let payload_raw: Option<String> = r.get("payload_json")?;
    let trace_raw: String = r.get("trace_json")?;
    let trace: CausalTraceContext = serde_json::from_str(&trace_raw)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e)))?;
    let resp_raw: Option<String> = r.get("response_json")?;
    let status_raw: String = r.get("status")?;
    let last_status: Option<i64> = r.get("last_http_status")?;
    Ok(OutboxMutationRecord {
        outbox_id: r.get("outbox_id")?,
        idempotency_key: r.get("idempotency_key")?,
        target_service: svc_raw.parse().unwrap_or(TrilogyServiceId::AumnCal),
        http_method: r.get("http_method")?,
        endpoint_path: r.get("endpoint_path")?,
        operation_kind: r.get("operation_kind")?,
        payload: payload_raw.map(|s| serde_json::from_str(&s).unwrap_or(Value::Null)),
        trace,
        depends_on_id: r.get("depends_on_id")?,
        priority: r.get("priority")?,
        status: OutboxEntryStatus::from_db(&status_raw),
        attempt_count: r.get::<_, i64>("attempt_count")?.max(0) as u32,
        max_attempts: r.get::<_, i64>("max_attempts")?.max(1) as u32,
        next_attempt_at_ms: r.get("next_attempt_at_ms")?,
        lease_owner: r.get("lease_owner")?,
        lease_until_ms: r.get("lease_until_ms")?,
        last_http_status: last_status.map(|v| v as u16),
        last_error: r.get("last_error")?,
        response_json: resp_raw.and_then(|s| serde_json::from_str(&s).ok()),
        created_at_ms: r.get("created_at_ms")?,
        updated_at_ms: r.get("updated_at_ms")?,
        delivered_at_ms: r.get("delivered_at_ms")?,
    })
}
