//! Outbox Dead-Letter Queue (DLQ) & Poison-Message Quarantine Engine.
//!
//! Tracks per-delivery failure histories, classifies errors into transient vs deterministic poison
//! categories (e.g. `403 bot was blocked by the user`, `400 chat not found`, malformed JSON schema),
//! computes bounded retry lease backoffs, persists quarantined records into a dedicated self-healing
//! SQLite table (`reliability_dead_letters`) without disturbing global `user_version` migrations,
//! and supports filtered operator replay and TTL retention sweeps.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::utf8::truncate_grapheme_bytes;
use super::{ReliabilityClock, default_clock};

const DLQ_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS reliability_dead_letters (
    dlq_id             TEXT PRIMARY KEY,
    source_queue       TEXT NOT NULL,
    item_id            TEXT NOT NULL,
    item_kind          TEXT NOT NULL,
    channel            TEXT,
    destination        TEXT,
    failure_category   TEXT NOT NULL,
    attempts           INTEGER NOT NULL,
    payload_sha256     TEXT NOT NULL,
    payload_json       TEXT NOT NULL,
    last_error         TEXT NOT NULL,
    error_history_json TEXT NOT NULL DEFAULT '[]',
    state              TEXT NOT NULL DEFAULT 'quarantined'
                         CHECK (state IN ('quarantined', 'replayed', 'discarded')),
    first_failed_at_ms INTEGER NOT NULL,
    quarantined_at_ms  INTEGER NOT NULL,
    replayed_at_ms     INTEGER,
    UNIQUE(source_queue, item_id)
);
CREATE INDEX IF NOT EXISTS idx_reliability_dlq_state_time
    ON reliability_dead_letters(state, quarantined_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_reliability_dlq_source_cat
    ON reliability_dead_letters(source_queue, failure_category, state);
";

/// Normalized failure taxonomy distinguishing transient transport blips from poison payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCategory {
    /// Network timeout, connection reset, DNS failure, HTTP 500/502/503/504, SQLite busy.
    TransientTransport,
    /// HTTP 429 Too Many Requests / Telegram ` retry after N `.
    RateLimited,
    /// Permanent destination error: bot blocked by user (403), chat deleted/not found (400), deactivated user.
    RecipientUnreachable,
    /// Deterministic JSON/UTF-8/entity/schema corruption that will fail identically on every retry.
    PayloadCorrupt,
    /// Security/authorization/approval policy refusal.
    PolicyRejected,
    /// Unclassified error; retried up to `max_attempts` before quarantine.
    Unknown,
}

impl FailureCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TransientTransport => "transient_transport",
            Self::RateLimited => "rate_limited",
            Self::RecipientUnreachable => "recipient_unreachable",
            Self::PayloadCorrupt => "payload_corrupt",
            Self::PolicyRejected => "policy_rejected",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "transient_transport" => Self::TransientTransport,
            "rate_limited" => Self::RateLimited,
            "recipient_unreachable" => Self::RecipientUnreachable,
            "payload_corrupt" => Self::PayloadCorrupt,
            "policy_rejected" => Self::PolicyRejected,
            _ => Self::Unknown,
        }
    }

    /// True if retrying the exact same payload to the exact same recipient cannot succeed without
    /// external operator or payload intervention.
    pub fn is_deterministic_poison(self) -> bool {
        matches!(
            self,
            Self::RecipientUnreachable | Self::PayloadCorrupt | Self::PolicyRejected
        )
    }
}

/// Classification result produced by [`classify_delivery_failure`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedFailure {
    pub category: FailureCategory,
    pub retry_after_hint_ms: Option<u64>,
    pub sanitized_error: String,
}

/// Classifies outbound channel, webhook, HTTP, MCP, or serialization error text into a
/// [`ClassifiedFailure`], extracting embedded Telegram/HTTP `retry after <secs>` hints.
pub fn classify_delivery_failure(raw_error: &str) -> ClassifiedFailure {
    let sanitized = truncate_grapheme_bytes(raw_error.trim(), 1024, "…");
    let lower = sanitized.to_ascii_lowercase();

    if let Some(secs) = extract_retry_after_seconds(&lower) {
        return ClassifiedFailure {
            category: FailureCategory::RateLimited,
            retry_after_hint_ms: Some(secs.saturating_mul(1_000).clamp(500, 3_600_000)),
            sanitized_error: sanitized,
        };
    }
    if lower.contains("429") || lower.contains("too many requests") || lower.contains("flood control") {
        return ClassifiedFailure {
            category: FailureCategory::RateLimited,
            retry_after_hint_ms: Some(5_000),
            sanitized_error: sanitized,
        };
    }
    if lower.contains("bot was blocked by the user")
        || lower.contains("user is deactivated")
        || lower.contains("chat not found")
        || lower.contains("bot was kicked")
        || lower.contains("have no rights to send a message")
        || lower.contains("peer_id_invalid")
    {
        return ClassifiedFailure {
            category: FailureCategory::RecipientUnreachable,
            retry_after_hint_ms: None,
            sanitized_error: sanitized,
        };
    }
    if lower.contains("invalid json")
        || lower.contains("eof while parsing")
        || lower.contains("missing field `")
        || lower.contains("unknown variant `")
        || lower.contains("message_too_long")
        || lower.contains("message is too long")
        || lower.contains("invalid utf-8")
    {
        return ClassifiedFailure {
            category: FailureCategory::PayloadCorrupt,
            retry_after_hint_ms: None,
            sanitized_error: sanitized,
        };
    }
    if lower.contains("unauthorized")
        || lower.contains("401")
        || lower.contains("policy") && lower.contains("denied")
        || lower.contains("outside allowed roots")
    {
        return ClassifiedFailure {
            category: FailureCategory::PolicyRejected,
            retry_after_hint_ms: None,
            sanitized_error: sanitized,
        };
    }
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("database is locked")
    {
        return ClassifiedFailure {
            category: FailureCategory::TransientTransport,
            retry_after_hint_ms: None,
            sanitized_error: sanitized,
        };
    }

    ClassifiedFailure {
        category: FailureCategory::Unknown,
        retry_after_hint_ms: None,
        sanitized_error: sanitized,
    }
}

fn extract_retry_after_seconds(lower: &str) -> Option<u64> {
    for marker in ["retry after ", "retry_after: ", "retry-after: ", "retry_after="] {
        if let Some(pos) = lower.find(marker) {
            let digits: String = lower[pos + marker.len()..]
                .chars()
                .skip_while(|c| *c == ' ' || *c == '"')
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(secs) = digits.parse::<u64>()
                && secs > 0
            {
                return Some(secs);
            }
        }
    }
    None
}

/// Policy governing retry attempts vs poison quarantine thresholds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantinePolicy {
    /// Maximum attempts for transient/unknown failures before moving to dead-letter quarantine.
    pub max_transient_attempts: u32,
    /// Maximum attempts for deterministic poison categories (`1` = immediate quarantine on first permanent failure).
    pub max_poison_attempts: u32,
    /// Maximum age from first failure before an undeliverable item is quarantined regardless of attempts.
    pub max_retry_age: Duration,
    /// Base backoff delay between retries when no `Retry-After` hint was supplied.
    pub base_backoff: Duration,
    /// Maximum backoff ceiling between retry leases.
    pub max_backoff: Duration,
    /// Retention period for `replayed` / `discarded` dead-letter history rows.
    pub terminal_retention: Duration,
    /// Maximum error-history entries stored per item.
    pub max_error_history: usize,
}

impl Default for QuarantinePolicy {
    fn default() -> Self {
        Self {
            max_transient_attempts: 8,
            max_poison_attempts: 2,
            max_retry_age: Duration::from_secs(6 * 3600),
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(300),
            terminal_retention: Duration::from_secs(7 * 86_400),
            max_error_history: 12,
        }
    }
}

/// Lifecycle status of a [`DeadLetterEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadLetterState {
    Quarantined,
    Replayed,
    Discarded,
}

impl DeadLetterState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Quarantined => "quarantined",
            Self::Replayed => "replayed",
            Self::Discarded => "discarded",
        }
    }

    fn from_db_str(s: &str) -> Self {
        match s {
            "replayed" => Self::Replayed,
            "discarded" => Self::Discarded,
            _ => Self::Quarantined,
        }
    }
}

/// Timestamped attempt failure entry inside [`DeadLetterEntry::error_history`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureAttemptLog {
    pub attempt: u32,
    pub category: FailureCategory,
    pub error: String,
    pub at_epoch_ms: i64,
}

/// Durable dead-letter record persisted in `reliability_dead_letters`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeadLetterEntry {
    pub dlq_id: String,
    pub source_queue: String,
    pub item_id: String,
    pub item_kind: String,
    pub channel: Option<String>,
    pub destination: Option<String>,
    pub failure_category: FailureCategory,
    pub attempts: u32,
    pub payload_sha256: String,
    pub payload_json: String,
    pub last_error: String,
    pub error_history: Vec<FailureAttemptLog>,
    pub state: DeadLetterState,
    pub first_failed_at_ms: i64,
    pub quarantined_at_ms: i64,
    pub replayed_at_ms: Option<i64>,
}

/// Input metadata describing a failed delivery/wakeup item being evaluated for retry vs quarantine.
#[derive(Debug, Clone)]
pub struct FailedDeliveryDescriptor<'a> {
    pub source_queue: &'a str,
    pub item_id: &'a str,
    pub item_kind: &'a str,
    pub channel: Option<&'a str>,
    pub destination: Option<&'a str>,
    pub payload_json: &'a str,
    pub raw_error: &'a str,
}

/// Action instructed by [`PoisonMessageTracker::record_failure`].
#[derive(Debug, Clone)]
pub enum FailureDisposition {
    /// Keep item in active queue and defer next claim until `next_retry_at_ms` (`retry_delay`).
    RetryAfter {
        attempt: u32,
        category: FailureCategory,
        retry_delay: Duration,
        next_retry_at_ms: i64,
    },
    /// Item exceeded poison/attempt/age thresholds and has been persisted to the DLQ; caller
    /// should stop retrying it in the primary queue!
    Quarantined(DeadLetterEntry),
}

#[derive(Debug, Clone)]
struct InMemoryStrikeRecord {
    attempts: u32,
    first_failed_at_ms: i64,
    history: Vec<FailureAttemptLog>,
}

/// Summary metrics across [`PoisonMessageTracker`] and SQLite `reliability_dead_letters`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeadLetterSummary {
    pub active_quarantined: usize,
    pub total_replayed: usize,
    pub total_discarded: usize,
    pub in_flight_tracked_failures: usize,
    pub quarantined_by_category: HashMap<String, usize>,
}

/// Filter criteria for listing or replaying quarantined dead letters.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeadLetterFilter {
    pub source_queue: Option<String>,
    pub category: Option<FailureCategory>,
    pub state: Option<DeadLetterState>,
    pub limit: usize,
}

/// Hybrid in-memory strike tracker + SQLite-persisted Dead-Letter Queue (`reliability_dead_letters`).
#[derive(Clone, Debug)]
pub struct PoisonMessageTracker {
    policy: QuarantinePolicy,
    clock: Arc<dyn ReliabilityClock>,
    strikes: Arc<Mutex<HashMap<(String, String), InMemoryStrikeRecord>>>,
}

impl Default for PoisonMessageTracker {
    fn default() -> Self {
        Self::new(QuarantinePolicy::default())
    }
}

impl PoisonMessageTracker {
    pub fn new(policy: QuarantinePolicy) -> Self {
        Self::with_clock(policy, default_clock())
    }

    pub fn with_clock(policy: QuarantinePolicy, clock: Arc<dyn ReliabilityClock>) -> Self {
        Self {
            policy,
            clock,
            strikes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn ensure_schema(&self, conn: &Connection) -> Result<()> {
        conn.execute_batch(DLQ_SCHEMA_SQL)?;
        Ok(())
    }

    /// Clears strike state once an item succeeds before hitting quarantine.
    pub fn clear_strikes(&self, source_queue: &str, item_id: &str) {
        let mut map = self.strikes.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&(source_queue.to_owned(), item_id.to_owned()));
    }

    /// Evaluates a delivery failure, either scheduling a bounded backoff retry or atomically
    /// persisting the item into `reliability_dead_letters` as [`DeadLetterState::Quarantined`].
    pub fn record_failure(
        &self,
        conn: &mut Connection,
        desc: &FailedDeliveryDescriptor<'_>,
    ) -> Result<FailureDisposition> {
        self.ensure_schema(conn)?;
        let classified = classify_delivery_failure(desc.raw_error);
        let now_ms = self.clock.wall_epoch_ms();
        let key = (desc.source_queue.to_owned(), desc.item_id.to_owned());

        let (attempts, first_failed_at_ms, history) = {
            let mut map = self.strikes.lock().unwrap_or_else(|e| e.into_inner());
            if map.len() >= 4096 && !map.contains_key(&key) {
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, v)| v.first_failed_at_ms)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                }
            }
            let entry = map.entry(key.clone()).or_insert_with(|| InMemoryStrikeRecord {
                attempts: 0,
                first_failed_at_ms: now_ms,
                history: Vec::new(),
            });
            entry.attempts = entry.attempts.saturating_add(1);
            if entry.history.len() >= self.policy.max_error_history.max(1) {
                entry.history.remove(0);
            }
            entry.history.push(FailureAttemptLog {
                attempt: entry.attempts,
                category: classified.category,
                error: classified.sanitized_error.clone(),
                at_epoch_ms: now_ms,
            });
            (entry.attempts, entry.first_failed_at_ms, entry.history.clone())
        };

        let age_ms = now_ms.saturating_sub(first_failed_at_ms).max(0) as u64;
        let max_age_ms = u64::try_from(self.policy.max_retry_age.as_millis()).unwrap_or(u64::MAX);
        let max_allowed = if classified.category.is_deterministic_poison() {
            self.policy.max_poison_attempts.max(1)
        } else {
            self.policy.max_transient_attempts.max(1)
        };

        if attempts >= max_allowed || age_ms >= max_age_ms {
            let entry = self.quarantine_to_db(
                conn,
                desc,
                classified.category,
                &classified.sanitized_error,
                attempts,
                first_failed_at_ms,
                now_ms,
                history,
            )?;
            self.clear_strikes(desc.source_queue, desc.item_id);
            return Ok(FailureDisposition::Quarantined(entry));
        }

        let retry_delay = match classified.retry_after_hint_ms {
            Some(hint_ms) => Duration::from_millis(hint_ms).min(self.policy.max_backoff),
            None => {
                let shift = attempts.saturating_sub(1).min(16);
                let base_ms = u64::try_from(self.policy.base_backoff.as_millis())
                    .unwrap_or(2_000)
                    .max(50);
                let max_ms = u64::try_from(self.policy.max_backoff.as_millis())
                    .unwrap_or(300_000)
                    .max(base_ms);
                Duration::from_millis(base_ms.saturating_mul(1u64 << shift).min(max_ms))
            }
        };
        let add_ms = i64::try_from(retry_delay.as_millis()).unwrap_or(300_000);

        Ok(FailureDisposition::RetryAfter {
            attempt: attempts,
            category: classified.category,
            retry_delay,
            next_retry_at_ms: now_ms.saturating_add(add_ms),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn quarantine_to_db(
        &self,
        conn: &mut Connection,
        desc: &FailedDeliveryDescriptor<'_>,
        category: FailureCategory,
        sanitized_error: &str,
        attempts: u32,
        first_failed_at_ms: i64,
        quarantined_at_ms: i64,
        history: Vec<FailureAttemptLog>,
    ) -> Result<DeadLetterEntry> {
        let digest = format!("{:x}", Sha256::digest(desc.payload_json.as_bytes()));
        let dlq_id = format!(
            "dlq_{:.24}",
            format!(
                "{:x}",
                Sha256::digest(format!("{}:{}", desc.source_queue, desc.item_id).as_bytes())
            )
        );
        let history_json = serde_json::to_string(&history)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO reliability_dead_letters (
                dlq_id, source_queue, item_id, item_kind, channel, destination,
                failure_category, attempts, payload_sha256, payload_json, last_error,
                error_history_json, state, first_failed_at_ms, quarantined_at_ms, replayed_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'quarantined', ?13, ?14, NULL)
            ON CONFLICT(source_queue, item_id) DO UPDATE SET
                failure_category = excluded.failure_category,
                attempts = reliability_dead_letters.attempts + excluded.attempts,
                payload_sha256 = excluded.payload_sha256,
                payload_json = excluded.payload_json,
                last_error = excluded.last_error,
                error_history_json = excluded.error_history_json,
                state = 'quarantined',
                quarantined_at_ms = excluded.quarantined_at_ms,
                replayed_at_ms = NULL",
            params![
                dlq_id,
                desc.source_queue,
                desc.item_id,
                desc.item_kind,
                desc.channel,
                desc.destination,
                category.as_str(),
                i64::from(attempts),
                digest,
                desc.payload_json,
                sanitized_error,
                history_json,
                first_failed_at_ms,
                quarantined_at_ms,
            ],
        )?;
        tx.commit()?;

        Ok(DeadLetterEntry {
            dlq_id,
            source_queue: desc.source_queue.to_owned(),
            item_id: desc.item_id.to_owned(),
            item_kind: desc.item_kind.to_owned(),
            channel: desc.channel.map(str::to_owned),
            destination: desc.destination.map(str::to_owned),
            failure_category: category,
            attempts,
            payload_sha256: digest,
            payload_json: desc.payload_json.to_owned(),
            last_error: sanitized_error.to_owned(),
            error_history: history,
            state: DeadLetterState::Quarantined,
            first_failed_at_ms,
            quarantined_at_ms,
            replayed_at_ms: None,
        })
    }

    pub fn get_entry(
        &self,
        conn: &Connection,
        source_queue: &str,
        item_id: &str,
    ) -> Result<Option<DeadLetterEntry>> {
        self.ensure_schema(conn)?;
        Ok(conn
            .query_row(
                "SELECT dlq_id, source_queue, item_id, item_kind, channel, destination,
                        failure_category, attempts, payload_sha256, payload_json, last_error,
                        error_history_json, state, first_failed_at_ms, quarantined_at_ms, replayed_at_ms
                 FROM reliability_dead_letters
                 WHERE source_queue = ?1 AND item_id = ?2",
                params![source_queue, item_id],
                read_dlq_row,
            )
            .optional()?)
    }

    pub fn list_entries(
        &self,
        conn: &Connection,
        filter: &DeadLetterFilter,
    ) -> Result<Vec<DeadLetterEntry>> {
        self.ensure_schema(conn)?;
        let limit = filter.limit.clamp(1, 500) as i64;
        let state_str = filter.state.map(DeadLetterState::as_str);
        let cat_str = filter.category.map(FailureCategory::as_str);
        let mut stmt = conn.prepare(
            "SELECT dlq_id, source_queue, item_id, item_kind, channel, destination,
                    failure_category, attempts, payload_sha256, payload_json, last_error,
                    error_history_json, state, first_failed_at_ms, quarantined_at_ms, replayed_at_ms
             FROM reliability_dead_letters
             WHERE (?1 IS NULL OR source_queue = ?1)
               AND (?2 IS NULL OR failure_category = ?2)
               AND (?3 IS NULL OR state = ?3)
             ORDER BY quarantined_at_ms DESC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![filter.source_queue, cat_str, state_str, limit],
            read_dlq_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Marks matching quarantined entries as `'replayed'` and returns them so the caller can
    /// re-enqueue them into `outbound_deliveries` or `wakeup_events` with fresh retry budgets.
    pub fn claim_for_replay(
        &self,
        conn: &mut Connection,
        source_queue: Option<&str>,
        max_batch: usize,
        include_deterministic_poison: bool,
    ) -> Result<Vec<DeadLetterEntry>> {
        self.ensure_schema(conn)?;
        let now_ms = self.clock.wall_epoch_ms();
        let limit = max_batch.clamp(1, 200) as i64;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let candidates: Vec<DeadLetterEntry> = {
            let mut stmt = tx.prepare(
                "SELECT dlq_id, source_queue, item_id, item_kind, channel, destination,
                        failure_category, attempts, payload_sha256, payload_json, last_error,
                        error_history_json, state, first_failed_at_ms, quarantined_at_ms, replayed_at_ms
                 FROM reliability_dead_letters
                 WHERE state = 'quarantined'
                   AND (?1 IS NULL OR source_queue = ?1)
                 ORDER BY quarantined_at_ms ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![source_queue, limit], read_dlq_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut replayed = Vec::new();
        for mut entry in candidates {
            if !include_deterministic_poison && entry.failure_category.is_deterministic_poison() {
                continue;
            }
            tx.execute(
                "UPDATE reliability_dead_letters
                 SET state = 'replayed', replayed_at_ms = ?2
                 WHERE dlq_id = ?1 AND state = 'quarantined'",
                params![entry.dlq_id, now_ms],
            )?;
            self.clear_strikes(&entry.source_queue, &entry.item_id);
            entry.state = DeadLetterState::Replayed;
            entry.replayed_at_ms = Some(now_ms);
            replayed.push(entry);
        }
        tx.commit()?;
        Ok(replayed)
    }

    /// Permanently discards a quarantined entry (e.g. operator acknowledged deleted Telegram chat).
    pub fn discard_entry(&self, conn: &Connection, dlq_id: &str) -> Result<bool> {
        self.ensure_schema(conn)?;
        let changed = conn.execute(
            "UPDATE reliability_dead_letters SET state = 'discarded'
             WHERE dlq_id = ?1 AND state = 'quarantined'",
            [dlq_id],
        )?;
        Ok(changed > 0)
    }

    /// Purges historical `'replayed'` and `'discarded'` rows older than `terminal_retention`.
    pub fn purge_expired_terminal(&self, conn: &Connection) -> Result<usize> {
        self.ensure_schema(conn)?;
        let retention_ms =
            i64::try_from(self.policy.terminal_retention.as_millis()).unwrap_or(7 * 86_400_000);
        let cutoff = self.clock.wall_epoch_ms().saturating_sub(retention_ms);
        let deleted = conn.execute(
            "DELETE FROM reliability_dead_letters
             WHERE state IN ('replayed', 'discarded') AND quarantined_at_ms <= ?1",
            [cutoff],
        )?;
        Ok(deleted)
    }

    pub fn summary(&self, conn: &Connection) -> Result<DeadLetterSummary> {
        self.ensure_schema(conn)?;
        let mut summary = DeadLetterSummary {
            in_flight_tracked_failures: self
                .strikes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            ..DeadLetterSummary::default()
        };
        let mut stmt = conn.prepare(
            "SELECT state, failure_category, COUNT(*)
             FROM reliability_dead_letters
             GROUP BY state, failure_category",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as usize,
            ))
        })?;
        for row in rows {
            let (state, cat, cnt) = row?;
            match state.as_str() {
                "quarantined" => {
                    summary.active_quarantined += cnt;
                    *summary.quarantined_by_category.entry(cat).or_insert(0) += cnt;
                }
                "replayed" => summary.total_replayed += cnt,
                "discarded" => summary.total_discarded += cnt,
                _ => {}
            }
        }
        Ok(summary)
    }
}

fn read_dlq_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeadLetterEntry> {
    let cat_raw: String = row.get(6)?;
    let attempts_raw: i64 = row.get(7)?;
    let history_raw: String = row.get(11)?;
    let state_raw: String = row.get(12)?;
    let error_history: Vec<FailureAttemptLog> =
        serde_json::from_str(&history_raw).unwrap_or_default();
    Ok(DeadLetterEntry {
        dlq_id: row.get(0)?,
        source_queue: row.get(1)?,
        item_id: row.get(2)?,
        item_kind: row.get(3)?,
        channel: row.get(4)?,
        destination: row.get(5)?,
        failure_category: FailureCategory::from_db_str(&cat_raw),
        attempts: u32::try_from(attempts_raw.max(0)).unwrap_or(u32::MAX),
        payload_sha256: row.get(8)?,
        payload_json: row.get(9)?,
        last_error: row.get(10)?,
        error_history,
        state: DeadLetterState::from_db_str(&state_raw),
        first_failed_at_ms: row.get(13)?,
        quarantined_at_ms: row.get(14)?,
        replayed_at_ms: row.get(15)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;

    #[test]
    fn classifies_errors_quarantines_poison_fast_and_replays_transient_dead_letters() -> Result<()> {
        let mut conn = Connection::open_in_memory()?;
        let clock = Arc::new(ManualClock::new(1_766_660_000_000));
        let tracker = PoisonMessageTracker::with_clock(
            QuarantinePolicy {
                max_transient_attempts: 3,
                max_poison_attempts: 1,
                max_retry_age: Duration::from_secs(600),
                base_backoff: Duration::from_secs(2),
                max_backoff: Duration::from_secs(60),
                terminal_retention: Duration::from_secs(3600),
                max_error_history: 8,
            },
            clock.clone(),
        );

        // 1. Rate-limit Retry-After parser extracts 17s hint.
        let rl = classify_delivery_failure("Telegram sendMessage failed: Too Many Requests: retry after 17");
        assert_eq!(rl.category, FailureCategory::RateLimited);
        assert_eq!(rl.retry_after_hint_ms, Some(17_000));

        // 2. Deterministic poison (`bot was blocked by the user`) quarantines on attempt 1!
        let poison_desc = FailedDeliveryDescriptor {
            source_queue: "outbound_deliveries",
            item_id: "outbox_reply_tg_99",
            item_kind: "chat_reply",
            channel: Some("telegram"),
            destination: Some("100099"),
            payload_json: r#"{"text":"hello"}"#,
            raw_error: "403 Forbidden: bot was blocked by the user",
        };
        match tracker.record_failure(&mut conn, &poison_desc)? {
            FailureDisposition::Quarantined(entry) => {
                assert_eq!(entry.failure_category, FailureCategory::RecipientUnreachable);
                assert_eq!(entry.attempts, 1);
            }
            other => panic!("expected immediate poison quarantine, got {other:?}"),
        }

        // 3. Transient 503 retries twice with exponential backoff, then quarantines on 3rd strike.
        let trans_desc = FailedDeliveryDescriptor {
            source_queue: "outbound_deliveries",
            item_id: "outbox_sched:job1",
            item_kind: "chat_reply",
            channel: Some("telegram"),
            destination: Some("100001"),
            payload_json: r#"{"text":"scheduled digest"}"#,
            raw_error: "HTTP 503 Service Unavailable",
        };
        match tracker.record_failure(&mut conn, &trans_desc)? {
            FailureDisposition::RetryAfter { attempt: 1, retry_delay, .. } => {
                assert_eq!(retry_delay, Duration::from_secs(2));
            }
            other => panic!("expected retry 1, got {other:?}"),
        }
        match tracker.record_failure(&mut conn, &trans_desc)? {
            FailureDisposition::RetryAfter { attempt: 2, retry_delay, .. } => {
                assert_eq!(retry_delay, Duration::from_secs(4));
            }
            other => panic!("expected retry 2, got {other:?}"),
        }
        assert!(matches!(
            tracker.record_failure(&mut conn, &trans_desc)?,
            FailureDisposition::Quarantined(_)
        ));

        let sum = tracker.summary(&conn)?;
        assert_eq!(sum.active_quarantined, 2);

        // Safe replay (`include_deterministic_poison = false`) replays ONLY the transient 503 item,
        // keeping the blocked-user poison item safely quarantined!
        let replayed = tracker.claim_for_replay(&mut conn, Some("outbound_deliveries"), 10, false)?;
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].item_id, "outbox_sched:job1");
        assert_eq!(tracker.summary(&conn)?.active_quarantined, 1);
        Ok(())
    }
}
