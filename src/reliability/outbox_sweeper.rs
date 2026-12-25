//! Durable Outbox Lease Sweeper, Stale-Claim Reclaimer, Schema/Index Drift Auditor, and
//! Crash-Consistent Online SQLite Snapshot Backup Verifier.
//!
//! Works directly against `aumn-agent`'s SQLite schema (`outbound_deliveries`, `wakeup_events`,
//! `inbound_updates`, `reminder_dispatches`, `subagent_tasks`) to detect and heal stuck leases,
//! orphaned pending deliveries lacking an active `outbox_delivery` wakeup, missing critical
//! indexes/tables, and verified online `VACUUM INTO` / backup snapshots.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::dead_letter::{
    FailedDeliveryDescriptor, FailureDisposition, PoisonMessageTracker,
};
use super::sqlite_wal::{IntegrityScanDepth, SqliteWalSupervisor};
use super::{HealthGrade, ReliabilityClock, default_clock};

/// Configuration for [`OutboxLeaseSweeper`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxSweepConfig {
    /// Grace margin past `claim_until_ms` before reclaiming an expired outbox or wakeup lease.
    pub lease_expiry_grace: Duration,
    /// Age threshold after which an `inbound_updates` `'pending'` claim (`claimed_at_ms`) is deemed stale.
    pub inbound_claim_timeout: Duration,
    /// Age threshold after which a `'pending'` `outbound_deliveries` row with no matching
    /// `'pending'`/`'processing'` `wakeup_events` row has its `outbox_delivery` wakeup synthesized.
    pub orphan_outbox_min_age: Duration,
    /// Maximum deliveries/events repaired in a single sweep transaction to bound SQLite write lock hold time.
    pub max_batch_per_sweep: usize,
    /// Maximum delivery attempts on `wakeup_events` before routing the failing wakeup into
    /// [`PoisonMessageTracker`] dead-letter quarantine.
    pub max_wakeup_attempts_before_dlq: i64,
}

impl Default for OutboxSweepConfig {
    fn default() -> Self {
        Self {
            lease_expiry_grace: Duration::from_secs(2),
            inbound_claim_timeout: Duration::from_secs(300),
            orphan_outbox_min_age: Duration::from_secs(15),
            max_batch_per_sweep: 128,
            max_wakeup_attempts_before_dlq: 10,
        }
    }
}

impl OutboxSweepConfig {
    pub fn sanitized(&self) -> Self {
        Self {
            lease_expiry_grace: self.lease_expiry_grace,
            inbound_claim_timeout: self.inbound_claim_timeout.max(Duration::from_secs(5)),
            orphan_outbox_min_age: self.orphan_outbox_min_age,
            max_batch_per_sweep: self.max_batch_per_sweep.clamp(1, 2048),
            max_wakeup_attempts_before_dlq: self.max_wakeup_attempts_before_dlq.clamp(2, 100),
        }
    }
}

/// Summary of a single [`OutboxLeaseSweeper::sweep_once`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxSweepReport {
    pub expired_outbox_leases_released: usize,
    pub expired_wakeup_leases_requeued: usize,
    pub stale_inbound_claims_released: usize,
    pub orphaned_outbox_wakeups_synthesized: usize,
    pub poison_wakeups_quarantined: usize,
    pub swept_at_ms: i64,
}

impl OutboxSweepReport {
    pub fn total_repairs(&self) -> usize {
        self.expired_outbox_leases_released
            + self.expired_wakeup_leases_requeued
            + self.stale_inbound_claims_released
            + self.orphaned_outbox_wakeups_synthesized
            + self.poison_wakeups_quarantined
    }
}

/// Queue backlog & age telemetry across `outbound_deliveries`, `wakeup_events`, and `inbound_updates`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueueBacklogMetrics {
    pub pending_outbox_count: usize,
    pub leased_outbox_count: usize,
    pub oldest_pending_outbox_age_ms: Option<u64>,
    pub pending_wakeups_count: usize,
    pub processing_wakeups_count: usize,
    pub failed_wakeups_count: usize,
    pub oldest_pending_wakeup_age_ms: Option<u64>,
    pub pending_inbound_count: usize,
    pub grade: HealthGrade,
}

#[derive(Debug, Default)]
struct SweeperTotals {
    sweeps_run: u64,
    outbox_leases_released: u64,
    wakeup_leases_requeued: u64,
    inbound_claims_released: u64,
    orphan_wakeups_synthesized: u64,
    poison_quarantined: u64,
}

/// Cumulative counters across the lifetime of an [`OutboxLeaseSweeper`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OutboxSweeperSnapshot {
    pub sweeps_run: u64,
    pub outbox_leases_released: u64,
    pub wakeup_leases_requeued: u64,
    pub inbound_claims_released: u64,
    pub orphan_wakeups_synthesized: u64,
    pub poison_quarantined: u64,
}

/// Heals stuck SQLite leases, synthesizes missing wakeup triggers for orphaned outbox rows,
/// and quarantines poison wakeup events that exceed `max_wakeup_attempts_before_dlq`.
#[derive(Clone, Debug)]
pub struct OutboxLeaseSweeper {
    cfg: OutboxSweepConfig,
    dlq: PoisonMessageTracker,
    clock: Arc<dyn ReliabilityClock>,
    totals: Arc<Mutex<SweeperTotals>>,
}

impl Default for OutboxLeaseSweeper {
    fn default() -> Self {
        Self::new(OutboxSweepConfig::default(), PoisonMessageTracker::default())
    }
}

impl OutboxLeaseSweeper {
    pub fn new(cfg: OutboxSweepConfig, dlq: PoisonMessageTracker) -> Self {
        Self::with_clock(cfg, dlq, default_clock())
    }

    pub fn with_clock(
        cfg: OutboxSweepConfig,
        dlq: PoisonMessageTracker,
        clock: Arc<dyn ReliabilityClock>,
    ) -> Self {
        Self {
            cfg: cfg.sanitized(),
            dlq,
            clock,
            totals: Arc::new(Mutex::new(SweeperTotals::default())),
        }
    }

    pub fn snapshot(&self) -> OutboxSweeperSnapshot {
        let g = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        OutboxSweeperSnapshot {
            sweeps_run: g.sweeps_run,
            outbox_leases_released: g.outbox_leases_released,
            wakeup_leases_requeued: g.wakeup_leases_requeued,
            inbound_claims_released: g.inbound_claims_released,
            orphan_wakeups_synthesized: g.orphan_wakeups_synthesized,
            poison_quarantined: g.poison_quarantined,
        }
    }

    /// Executes one bounded, atomic repair sweep across `outbound_deliveries`, `wakeup_events`,
    /// and `inbound_updates` (tolerating partial test schemas where optional tables may be absent).
    pub fn sweep_once(&self, conn: &mut Connection) -> Result<OutboxSweepReport> {
        let now_ms = self.clock.wall_epoch_ms();
        let grace_ms = i64::try_from(self.cfg.lease_expiry_grace.as_millis()).unwrap_or(2_000);
        let lease_cutoff = now_ms.saturating_sub(grace_ms);
        let inbound_timeout_ms =
            i64::try_from(self.cfg.inbound_claim_timeout.as_millis()).unwrap_or(300_000);
        let inbound_cutoff = now_ms.saturating_sub(inbound_timeout_ms);
        let orphan_age_ms =
            i64::try_from(self.cfg.orphan_outbox_min_age.as_millis()).unwrap_or(15_000);
        let orphan_cutoff = now_ms.saturating_sub(orphan_age_ms);
        let batch_limit = self.cfg.max_batch_per_sweep as i64;

        let tables = existing_table_names(conn)?;
        let mut report = OutboxSweepReport {
            swept_at_ms: now_ms,
            ..OutboxSweepReport::default()
        };

        // 1. Identify poison wakeup_events exceeding `max_wakeup_attempts_before_dlq` before
        //    requeueing expired processing leases so poison items stop cycling!
        let mut poison_candidates: Vec<(String, String, Option<String>, Option<String>, String, String)> =
            Vec::new();
        if tables.contains("wakeup_events") {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            {
                let mut stmt = tx.prepare(
                    "SELECT event_id, source_kind, channel, chat_id, payload_json,
                            COALESCE(last_error, 'exceeded max wakeup attempts')
                     FROM wakeup_events
                     WHERE status IN ('pending', 'processing', 'failed')
                       AND attempts >= ?1
                       AND (status != 'processing' OR claim_until_ms <= ?2)
                     ORDER BY updated_at_ms ASC
                     LIMIT ?3",
                )?;
                let rows = stmt.query_map(
                    params![self.cfg.max_wakeup_attempts_before_dlq, lease_cutoff, batch_limit],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )?;
                for item in rows {
                    poison_candidates.push(item?);
                }
            }
            for (ev_id, _, _, _, _, _) in &poison_candidates {
                tx.execute(
                    "UPDATE wakeup_events
                     SET status = 'failed', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
                     WHERE event_id = ?1",
                    params![ev_id, now_ms],
                )?;
            }
            tx.commit()?;
        }

        for (ev_id, kind, ch, chat, payload, last_err) in poison_candidates {
            let desc = FailedDeliveryDescriptor {
                source_queue: "wakeup_events",
                item_id: &ev_id,
                item_kind: &kind,
                channel: ch.as_deref(),
                destination: chat.as_deref(),
                payload_json: &payload,
                raw_error: &last_err,
            };
            // Force quarantine by recording into DLQ directly once max wakeup attempts reached.
            let mut attempts_logged = 0;
            loop {
                attempts_logged += 1;
                match self.dlq.record_failure(conn, &desc)? {
                    FailureDisposition::Quarantined(_) => {
                        report.poison_wakeups_quarantined += 1;
                        break;
                    }
                    FailureDisposition::RetryAfter { .. } if attempts_logged < 16 => continue,
                    FailureDisposition::RetryAfter { .. } => break,
                }
            }
        }

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 2. Release expired leases on `outbound_deliveries`.
        if tables.contains("outbound_deliveries")
            && table_has_column(&tx, "outbound_deliveries", "claim_until_ms")?
        {
            report.expired_outbox_leases_released = tx.execute(
                "UPDATE outbound_deliveries
                 SET claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?1
                 WHERE rowid IN (
                     SELECT rowid FROM outbound_deliveries
                     WHERE status = 'pending'
                       AND claim_token IS NOT NULL
                       AND claim_until_ms > 0
                       AND claim_until_ms <= ?2
                     ORDER BY claim_until_ms ASC
                     LIMIT ?3
                 )",
                params![now_ms, lease_cutoff, batch_limit],
            )?;
        }

        // 3. Requeue expired `'processing'` leases on `wakeup_events` (that are still below DLQ threshold).
        if tables.contains("wakeup_events") {
            report.expired_wakeup_leases_requeued = tx.execute(
                "UPDATE wakeup_events
                 SET status = 'pending',
                     claim_token = NULL,
                     claim_until_ms = 0,
                     updated_at_ms = ?1
                 WHERE rowid IN (
                     SELECT rowid FROM wakeup_events
                     WHERE status = 'processing'
                       AND claim_until_ms > 0
                       AND claim_until_ms <= ?2
                       AND attempts < ?3
                     ORDER BY claim_until_ms ASC
                     LIMIT ?4
                 )",
                params![
                    now_ms,
                    lease_cutoff,
                    self.cfg.max_wakeup_attempts_before_dlq,
                    batch_limit
                ],
            )?;
        }

        // 4. Release stale `claimed_at_ms` claims on `inbound_updates`.
        if tables.contains("inbound_updates")
            && table_has_column(&tx, "inbound_updates", "claimed_at_ms")?
        {
            report.stale_inbound_claims_released = tx.execute(
                "UPDATE inbound_updates
                 SET claimed_at_ms = NULL, updated_at_ms = ?1
                 WHERE rowid IN (
                     SELECT rowid FROM inbound_updates
                     WHERE status = 'pending'
                       AND claimed_at_ms IS NOT NULL
                       AND claimed_at_ms <= ?2
                     ORDER BY claimed_at_ms ASC
                     LIMIT ?3
                 )",
                params![now_ms, inbound_cutoff, batch_limit],
            )?;
        }

        // 5. Synthesize missing `outbox_delivery` wakeups for orphaned `pending` `outbound_deliveries`.
        if tables.contains("outbound_deliveries") && tables.contains("wakeup_events") {
            let orphaned_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT d.delivery_id
                     FROM outbound_deliveries d
                     WHERE d.status = 'pending'
                       AND d.created_at_ms <= ?1
                       AND NOT EXISTS (
                           SELECT 1 FROM wakeup_events w
                           WHERE w.event_id = ('outbox:' || d.delivery_id)
                             AND w.status IN ('pending', 'processing')
                       )
                     ORDER BY d.created_at_ms ASC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![orphan_cutoff, batch_limit], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };

            for did in orphaned_ids {
                let ev_id = format!("outbox:{did}");
                let payload = serde_json::json!({ "delivery_id": did }).to_string();
                let changed = tx.execute(
                    "INSERT INTO wakeup_events (
                        event_id, source_kind, priority, channel, chat_id, coalesce_key,
                        respect_quiet, payload_json, status, claim_token, claim_until_ms,
                        attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                     ) VALUES (?1, 'outbox_delivery', 95, NULL, NULL, NULL, 0, ?2, 'pending', NULL, 0, 0, ?3, NULL, ?3, ?3)
                     ON CONFLICT(event_id) DO UPDATE SET
                        status = 'pending',
                        payload_json = excluded.payload_json,
                        claim_token = NULL,
                        claim_until_ms = 0,
                        available_at_ms = excluded.available_at_ms,
                        updated_at_ms = excluded.updated_at_ms
                     WHERE wakeup_events.status IN ('done', 'failed')
                       AND wakeup_events.attempts < ?4",
                    params![
                        ev_id,
                        payload,
                        now_ms,
                        self.cfg.max_wakeup_attempts_before_dlq
                    ],
                )?;
                report.orphaned_outbox_wakeups_synthesized += changed;
            }
        }

        tx.commit()?;

        let mut g = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        g.sweeps_run += 1;
        g.outbox_leases_released += report.expired_outbox_leases_released as u64;
        g.wakeup_leases_requeued += report.expired_wakeup_leases_requeued as u64;
        g.inbound_claims_released += report.stale_inbound_claims_released as u64;
        g.orphan_wakeups_synthesized += report.orphaned_outbox_wakeups_synthesized as u64;
        g.poison_quarantined += report.poison_wakeups_quarantined as u64;

        Ok(report)
    }

    /// Collects queue depth and oldest-item latency across durable SQLite queues.
    pub fn inspect_backlog(&self, conn: &Connection) -> Result<QueueBacklogMetrics> {
        let now_ms = self.clock.wall_epoch_ms();
        let tables = existing_table_names(conn)?;
        let mut metrics = QueueBacklogMetrics {
            grade: HealthGrade::Healthy,
            ..QueueBacklogMetrics::default()
        };

        if tables.contains("outbound_deliveries") {
            let has_lease = table_has_column(conn, "outbound_deliveries", "claim_until_ms")?;
            let (pending, min_created): (i64, Option<i64>) = conn.query_row(
                "SELECT COUNT(*), MIN(created_at_ms) FROM outbound_deliveries WHERE status = 'pending'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            metrics.pending_outbox_count = pending.max(0) as usize;
            metrics.oldest_pending_outbox_age_ms =
                min_created.map(|ts| now_ms.saturating_sub(ts).max(0) as u64);
            if has_lease {
                let leased: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM outbound_deliveries WHERE status = 'pending' AND claim_until_ms > ?1",
                    [now_ms],
                    |r| r.get(0),
                )?;
                metrics.leased_outbox_count = leased.max(0) as usize;
            }
        }

        if tables.contains("wakeup_events") {
            let (pending, proc_cnt, failed, min_avail): (i64, i64, i64, Option<i64>) = conn
                .query_row(
                    "SELECT
                        COUNT(*) FILTER (WHERE status = 'pending'),
                        COUNT(*) FILTER (WHERE status = 'processing'),
                        COUNT(*) FILTER (WHERE status = 'failed'),
                        MIN(available_at_ms) FILTER (WHERE status = 'pending' AND available_at_ms <= ?1)
                     FROM wakeup_events",
                    [now_ms],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
            metrics.pending_wakeups_count = pending.max(0) as usize;
            metrics.processing_wakeups_count = proc_cnt.max(0) as usize;
            metrics.failed_wakeups_count = failed.max(0) as usize;
            metrics.oldest_pending_wakeup_age_ms =
                min_avail.map(|ts| now_ms.saturating_sub(ts).max(0) as u64);
        }

        if tables.contains("inbound_updates") {
            let pending_in: i64 = conn.query_row(
                "SELECT COUNT(*) FROM inbound_updates WHERE status = 'pending'",
                [],
                |r| r.get(0),
            )?;
            metrics.pending_inbound_count = pending_in.max(0) as usize;
        }

        if metrics
            .oldest_pending_outbox_age_ms
            .is_some_and(|age| age > 15 * 60_000)
            || metrics.pending_outbox_count > 500
        {
            metrics.grade = HealthGrade::Degraded;
        }
        if metrics
            .oldest_pending_outbox_age_ms
            .is_some_and(|age| age > 2 * 3_600_000)
            || metrics.pending_outbox_count > 5_000
        {
            metrics.grade = HealthGrade::Tripped;
        }

        Ok(metrics)
    }
}

/// Declarative expectation for a critical SQLite table and its required columns/indexes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpectedTableSpec {
    pub table_name: String,
    pub required_columns: Vec<String>,
    pub required_indexes: Vec<String>,
}

/// Schema drift audit result produced by [`verify_agent_schema_posture`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaDriftReport {
    pub user_version: i64,
    pub missing_tables: Vec<String>,
    pub missing_columns: BTreeMap<String, Vec<String>>,
    pub missing_indexes: BTreeMap<String, Vec<String>>,
    pub healthy: bool,
}

/// Returns the canonical core table & index contract expected on an initialized `aumn-agent` v19 DB.
pub fn default_agent_schema_specs() -> Vec<ExpectedTableSpec> {
    vec![
        ExpectedTableSpec {
            table_name: "chat_messages".into(),
            required_columns: vec![
                "id".into(),
                "session_key".into(),
                "role".into(),
                "content_json".into(),
                "created_at_ms".into(),
            ],
            required_indexes: vec!["idx_chat_messages_session".into()],
        },
        ExpectedTableSpec {
            table_name: "outbound_deliveries".into(),
            required_columns: vec![
                "delivery_id".into(),
                "kind".into(),
                "payload_json".into(),
                "status".into(),
                "claim_token".into(),
                "claim_until_ms".into(),
                "created_at_ms".into(),
            ],
            required_indexes: vec!["idx_outbound_deliveries_pending".into()],
        },
        ExpectedTableSpec {
            table_name: "inbound_updates".into(),
            required_columns: vec![
                "channel".into(),
                "update_id".into(),
                "chat_id".into(),
                "status".into(),
                "inbound_lane".into(),
                "claimed_at_ms".into(),
            ],
            required_indexes: vec!["idx_inbound_updates_pending".into()],
        },
        ExpectedTableSpec {
            table_name: "wakeup_events".into(),
            required_columns: vec![
                "event_id".into(),
                "source_kind".into(),
                "priority".into(),
                "status".into(),
                "claim_token".into(),
                "claim_until_ms".into(),
                "attempts".into(),
                "available_at_ms".into(),
            ],
            required_indexes: Vec::new(),
        },
        ExpectedTableSpec {
            table_name: "subagent_tasks".into(),
            required_columns: vec![
                "task_id".into(),
                "role".into(),
                "status".into(),
                "backend".into(),
                "started_at_ms".into(),
            ],
            required_indexes: Vec::new(),
        },
    ]
}

/// Verifies that `conn` satisfies `specs` without mutating any schema state.
pub fn verify_schema_posture(
    conn: &Connection,
    specs: &[ExpectedTableSpec],
) -> Result<SchemaDriftReport> {
    let user_version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap_or(0);
    let tables = existing_table_names(conn)?;
    let indexes = existing_index_names(conn)?;

    let mut missing_tables = Vec::new();
    let mut missing_columns = BTreeMap::new();
    let mut missing_indexes = BTreeMap::new();

    for spec in specs {
        if !tables.contains(&spec.table_name) {
            missing_tables.push(spec.table_name.clone());
            continue;
        }
        let cols = table_column_set(conn, &spec.table_name)?;
        let absent_cols: Vec<String> = spec
            .required_columns
            .iter()
            .filter(|c| !cols.contains(*c))
            .cloned()
            .collect();
        if !absent_cols.is_empty() {
            missing_columns.insert(spec.table_name.clone(), absent_cols);
        }
        let absent_idxs: Vec<String> = spec
            .required_indexes
            .iter()
            .filter(|idx| !indexes.contains(*idx))
            .cloned()
            .collect();
        if !absent_idxs.is_empty() {
            missing_indexes.insert(spec.table_name.clone(), absent_idxs);
        }
    }

    let healthy =
        missing_tables.is_empty() && missing_columns.is_empty() && missing_indexes.is_empty();
    Ok(SchemaDriftReport {
        user_version,
        missing_tables,
        missing_columns,
        missing_indexes,
        healthy,
    })
}

/// Audits `conn` against [`default_agent_schema_specs`].
pub fn verify_agent_schema_posture(conn: &Connection) -> Result<SchemaDriftReport> {
    verify_schema_posture(conn, &default_agent_schema_specs())
}

/// Receipt emitted after creating and verifying a crash-consistent online SQLite snapshot via
/// `VACUUM INTO`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifiedSnapshotReceipt {
    pub snapshot_path: std::path::PathBuf,
    pub size_bytes: u64,
    pub user_version: i64,
    pub page_count: i64,
    pub integrity_verified: bool,
    pub created_at_ms: i64,
}

/// Creates a crash-consistent, defragmented online SQLite snapshot at `dest_path` using
/// `VACUUM INTO ?1`, enforces `0o600` private permissions on Unix, and runs a full B-tree & FK
/// integrity check on the resulting snapshot before certifying it.
pub fn create_verified_online_snapshot(
    source_conn: &Connection,
    dest_path: &Path,
) -> Result<VerifiedSnapshotReceipt> {
    ensure!(
        !dest_path.exists(),
        "snapshot destination {} already exists; refusing to overwrite",
        dest_path.display()
    );
    if let Some(parent) = dest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create snapshot parent dir {}", parent.display()))?;
    }

    let dest_str = dest_path
        .to_str()
        .context("snapshot destination path must be valid UTF-8")?;
    source_conn
        .execute("VACUUM INTO ?1", [dest_str])
        .with_context(|| format!("VACUUM INTO {}", dest_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dest_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 snapshot {}", dest_path.display()))?;
    }

    let verify_conn = Connection::open(dest_path)
        .with_context(|| format!("open snapshot for verification {}", dest_path.display()))?;
    verify_conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    let sup = SqliteWalSupervisor::default();
    let health = sup.run_maintenance_audit(
        &verify_conn,
        IntegrityScanDepth::FullCheck,
        false,
        false,
    )?;
    if !health.integrity_ok {
        let _ = std::fs::remove_file(dest_path);
        anyhow::bail!(
            "online SQLite snapshot failed integrity verification: {:?}",
            health.integrity_messages
        );
    }

    let size_bytes = std::fs::metadata(dest_path)?.len();
    Ok(VerifiedSnapshotReceipt {
        snapshot_path: dest_path.to_path_buf(),
        size_bytes,
        user_version: health.pragmas.user_version,
        page_count: health.pragmas.page_count,
        integrity_verified: true,
        created_at_ms: health.inspected_at_ms,
    })
}

fn existing_table_names(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut stmt =
        conn.prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<BTreeSet<_>>>()?)
}

fn existing_index_names(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'index'")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<BTreeSet<_>>>()?)
}

fn table_column_set(conn: &Connection, table: &str) -> Result<BTreeSet<String>> {
    if !table
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Ok(BTreeSet::new());
    }
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    Ok(rows.collect::<rusqlite::Result<BTreeSet<_>>>()?)
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    Ok(table_column_set(conn, table)?.contains(col))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::{ManualClock, QuarantinePolicy};
    use crate::store::Store;

    #[test]
    fn heals_expired_leases_synthesizes_orphan_outbox_wakeups_verifies_schema_and_snapshots() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("agent_sweep.db");
        let store = Store::open(&db_path)?;

        let mut raw_conn = Connection::open(&db_path)?;
        raw_conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;

        // 1. Live Store v19 schema must pass `verify_agent_schema_posture` with zero drift!
        let drift = verify_agent_schema_posture(&raw_conn)?;
        assert!(drift.healthy, "unexpected schema drift: {drift:?}");

        let base_ms = 1_766_660_000_000i64;
        let clock = Arc::new(ManualClock::new(base_ms + 120_000));
        let dlq = PoisonMessageTracker::with_clock(
            QuarantinePolicy {
                max_transient_attempts: 2,
                max_poison_attempts: 1,
                ..QuarantinePolicy::default()
            },
            clock.clone(),
        );
        let sweeper = OutboxLeaseSweeper::with_clock(
            OutboxSweepConfig {
                max_wakeup_attempts_before_dlq: 5,
                ..OutboxSweepConfig::default()
            },
            dlq.clone(),
            clock,
        );

        // Seed: (a) an orphaned pending outbox row with an expired lease and NO wakeup row,
        //       (b) an expired `'processing'` wakeup below attempt limit,
        //       (c) a poison `'processing'` wakeup with `attempts = 6 >= 5`.
        raw_conn.execute(
            "INSERT INTO outbound_deliveries (
                delivery_id, kind, payload_json, status, claim_token, claim_until_ms, created_at_ms, updated_at_ms
             ) VALUES ('outbox_orphan_1', 'chat_reply', '{\"text\":\"hi\"}', 'pending', 'dead_tok', ?1, ?1, ?1)",
            [base_ms],
        )?;
        raw_conn.execute(
            "INSERT INTO wakeup_events (
                event_id, source_kind, priority, respect_quiet, payload_json, status,
                claim_token, claim_until_ms, attempts, available_at_ms, created_at_ms, updated_at_ms
             ) VALUES ('timer:recoverable', 'timer_task', 60, 0, '{}', 'processing', 'tok1', ?1, 1, ?1, ?1, ?1)",
            [base_ms],
        )?;
        raw_conn.execute(
            "INSERT INTO wakeup_events (
                event_id, source_kind, priority, respect_quiet, payload_json, status,
                claim_token, claim_until_ms, attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
             ) VALUES ('timer:poison', 'timer_task', 60, 0, '{\"bad\":1}', 'processing', 'tok2', ?1, 6, ?1, '503 boom', ?1, ?1)",
            [base_ms],
        )?;

        let sweep = sweeper.sweep_once(&mut raw_conn)?;
        assert_eq!(sweep.expired_outbox_leases_released, 1);
        assert_eq!(sweep.orphaned_outbox_wakeups_synthesized, 1);
        assert_eq!(sweep.expired_wakeup_leases_requeued, 1);
        assert_eq!(sweep.poison_wakeups_quarantined, 1);
        assert_eq!(dlq.summary(&raw_conn)?.active_quarantined, 1);
        assert!(store.get_wakeup_event("outbox:outbox_orphan_1")?.is_some());

        // 2. Online crash-consistent `VACUUM INTO` snapshot must verify cleanly with 0600 permissions.
        let snap_path = tmp.path().join("backup/agent_snapshot.db");
        let receipt = create_verified_online_snapshot(&raw_conn, &snap_path)?;
        assert!(receipt.integrity_verified);
        assert!(receipt.size_bytes > 0);
        Ok(())
    }
}
