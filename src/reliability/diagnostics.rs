//! Unified Self-Healing Health Diagnostics & Automated Remediation Playbook Engine.
//!
//! Aggregates telemetry across [`CircuitBreakerRegistry`], [`SqliteWalSupervisor`],
//! [`OutboxLeaseSweeper`], [`PoisonMessageTracker`], [`TransportSupervisor`],
//! [`BulkheadIsolationPool`], [`HangWatchdog`], and [`SubprocessLeaseRegistry`] into a structured
//! [`SystemDiagnosticsBundle`], and runs hysteresis-guarded self-healing remediations so transient
//! stalls, WAL bloat, orphaned outbox rows, and expired subprocess leases heal automatically.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::bulkhead::{BulkheadIsolationPool, BulkheadPartitionSnapshot};
use super::circuit_breaker::{CircuitBreakerRegistry, CircuitBreakerSnapshot};
use super::dead_letter::{DeadLetterSummary, PoisonMessageTracker};
use super::outbox_sweeper::{
    OutboxLeaseSweeper, OutboxSweepReport, QueueBacklogMetrics, SchemaDriftReport,
    verify_agent_schema_posture,
};
use super::sqlite_wal::{IntegrityScanDepth, SqliteHealthReport, SqliteWalSupervisor};
use super::transport_supervisor::{EndpointHealthSnapshot, TransportSupervisor};
use super::watchdog::{
    DeadlockCycle, HangWatchdog, ReapedSubprocessInfo, SubprocessLeaseRegistry, WaitForGraph,
    WatchdogScanReport,
};
use super::{HealthGrade, ReliabilityClock, default_clock};

/// Discrete self-healing action executed by [`SelfHealingDiagnosticsEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RemediationAction {
    AdaptiveWalCheckpoint {
        mode: String,
        checkpointed_frames: i64,
    },
    SweptStaleLeasesAndOrphans {
        repairs: usize,
    },
    CancelledDeadlockedTasks {
        cancelled_count: usize,
    },
    ReapedExpiredSubprocesses {
        reaped_count: usize,
    },
    EvictedIdleCircuitBreakers {
        evicted_count: usize,
    },
    PurgedExpiredDeadLetters {
        purged_count: usize,
    },
}

/// Configuration for [`SelfHealingDiagnosticsEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfHealingConfig {
    /// Minimum cooldown between consecutive automated SQLite repair/checkpoint sweeps so
    /// high-frequency health polls never thrash disk I/O.
    pub min_remediation_interval: Duration,
    /// Integrity check depth used during routine live diagnostic passes.
    pub routine_integrity_depth: IntegrityScanDepth,
    /// Whether confirmed watchdog deadlocks should automatically fire cooperative cancellation tokens.
    pub auto_cancel_deadlocked_tasks: bool,
    /// Whether WAL checkpoints during live self-healing may use blocking `TRUNCATE`.
    pub allow_blocking_wal_truncate: bool,
}

impl Default for SelfHealingConfig {
    fn default() -> Self {
        Self {
            min_remediation_interval: Duration::from_secs(30),
            routine_integrity_depth: IntegrityScanDepth::QuickCheck,
            auto_cancel_deadlocked_tasks: true,
            allow_blocking_wal_truncate: false,
        }
    }
}

/// Comprehensive point-in-time diagnostic bundle covering storage, queues, transports,
/// bulkheads, watchdogs, and executed self-healing actions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemDiagnosticsBundle {
    pub overall_grade: HealthGrade,
    pub sqlite_health: Option<SqliteHealthReport>,
    pub schema_posture: Option<SchemaDriftReport>,
    pub queue_backlog: Option<QueueBacklogMetrics>,
    pub dead_letters: Option<DeadLetterSummary>,
    pub sweep_report: Option<OutboxSweepReport>,
    pub circuits: Vec<CircuitBreakerSnapshot>,
    pub transports: Vec<EndpointHealthSnapshot>,
    pub bulkheads: Vec<BulkheadPartitionSnapshot>,
    pub watchdog: WatchdogScanReport,
    pub wait_graph_cycles: Vec<DeadlockCycle>,
    pub reaped_subprocesses: Vec<ReapedSubprocessInfo>,
    pub remediations_applied: Vec<RemediationAction>,
    pub findings: Vec<String>,
    pub generated_at_ms: i64,
}

#[derive(Debug, Default)]
struct EngineHistory {
    last_db_remediation_mono_ms: Option<u64>,
    total_passes: u64,
    total_remediations: u64,
    remediation_counts: HashMap<String, u64>,
}

/// Unified reliability supervisor wiring all `src/reliability/` subsystems into one coherent
/// self-healing control plane.
#[derive(Clone, Debug)]
pub struct SelfHealingDiagnosticsEngine {
    cfg: SelfHealingConfig,
    clock: Arc<dyn ReliabilityClock>,
    pub circuits: CircuitBreakerRegistry,
    pub wal_supervisor: SqliteWalSupervisor,
    pub dlq: PoisonMessageTracker,
    pub sweeper: OutboxLeaseSweeper,
    pub transports: TransportSupervisor,
    pub bulkheads: BulkheadIsolationPool,
    pub watchdog: HangWatchdog,
    pub wait_graph: WaitForGraph,
    pub subprocesses: SubprocessLeaseRegistry,
    history: Arc<Mutex<EngineHistory>>,
}

impl Default for SelfHealingDiagnosticsEngine {
    fn default() -> Self {
        Self::new(SelfHealingConfig::default())
    }
}

impl SelfHealingDiagnosticsEngine {
    pub fn new(cfg: SelfHealingConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: SelfHealingConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        let dlq = PoisonMessageTracker::with_clock(Default::default(), Arc::clone(&clock));
        let sweeper = OutboxLeaseSweeper::with_clock(
            Default::default(),
            dlq.clone(),
            Arc::clone(&clock),
        );
        Self {
            cfg,
            circuits: CircuitBreakerRegistry::with_clock(
                Default::default(),
                Arc::clone(&clock),
                512,
                Duration::from_secs(3600),
            ),
            wal_supervisor: SqliteWalSupervisor::with_clock(Default::default(), Arc::clone(&clock)),
            dlq,
            sweeper,
            transports: TransportSupervisor::with_clock(Default::default(), Arc::clone(&clock)),
            bulkheads: BulkheadIsolationPool::with_clock(Default::default(), Arc::clone(&clock)),
            watchdog: HangWatchdog::with_clock(Default::default(), Arc::clone(&clock)),
            wait_graph: WaitForGraph::new(),
            subprocesses: SubprocessLeaseRegistry::with_clock(Arc::clone(&clock)),
            clock,
            history: Arc::new(Mutex::new(EngineHistory::default())),
        }
    }

    pub fn stats(&self) -> (u64, u64, HashMap<String, u64>) {
        let h = self.history.lock().unwrap_or_else(|e| e.into_inner());
        (h.total_passes, h.total_remediations, h.remediation_counts.clone())
    }

    /// Runs a full diagnostic + self-healing pass. If `conn` is provided, also inspects & heals
    /// SQLite WAL, schema posture, stale outbox/wakeup/inbound leases, and dead-letter retention.
    pub fn evaluate_and_heal(
        &self,
        mut conn: Option<&mut Connection>,
    ) -> Result<SystemDiagnosticsBundle> {
        let now_mono_ms = self.clock.monotonic_ms();
        let wall_ms = self.clock.wall_epoch_ms();
        let min_interval_ms =
            u64::try_from(self.cfg.min_remediation_interval.as_millis()).unwrap_or(30_000);

        let allow_db_remediation = {
            let h = self.history.lock().unwrap_or_else(|e| e.into_inner());
            h.last_db_remediation_mono_ms
                .is_none_or(|last| now_mono_ms.saturating_sub(last) >= min_interval_ms)
        };

        let mut overall = HealthGrade::Healthy;
        let mut remediations = Vec::new();
        let mut findings = Vec::new();

        // 1. Watchdog & Wait-For-Graph deadlock detection + expired subprocess lease reaping.
        let watchdog_report = self
            .watchdog
            .scan_stalled_tasks(self.cfg.auto_cancel_deadlocked_tasks);
        overall = overall.max(watchdog_report.grade);
        if watchdog_report.auto_cancelled_count > 0 {
            remediations.push(RemediationAction::CancelledDeadlockedTasks {
                cancelled_count: watchdog_report.auto_cancelled_count,
            });
        }
        for hung in &watchdog_report.confirmed_deadlocks {
            findings.push(format!(
                "task `{}` ({}) stalled in phase `{}` for {}ms",
                hung.task_id, hung.component, hung.phase, hung.stalled_for_ms
            ));
        }

        let wait_cycles = self.wait_graph.detect_all_cycles();
        if !wait_cycles.is_empty() {
            overall = HealthGrade::Tripped;
            for c in &wait_cycles {
                findings.push(format!(
                    "wait-for-graph deadlock cycle: {}",
                    c.actor_chain.join(" -> ")
                ));
            }
        }

        let reaped = self.subprocesses.reap_expired();
        if !reaped.is_empty() {
            overall = overall.max(HealthGrade::Degraded);
            remediations.push(RemediationAction::ReapedExpiredSubprocesses {
                reaped_count: reaped.len(),
            });
        }

        // 2. Circuit breakers, transports, and bulkheads.
        let evicted_cb = self.circuits.evict_idle();
        if evicted_cb > 0 {
            remediations.push(RemediationAction::EvictedIdleCircuitBreakers {
                evicted_count: evicted_cb,
            });
        }
        let circuit_snaps = self.circuits.snapshots();
        for cb in &circuit_snaps {
            if matches!(
                cb.state,
                super::CircuitState::Open | super::CircuitState::ForcedOpen
            ) {
                overall = overall.max(HealthGrade::Degraded);
                findings.push(format!(
                    "circuit breaker `{}` is {:?} (cooldown {}ms)",
                    cb.name, cb.state, cb.remaining_cooldown_ms
                ));
            }
        }

        let transport_snaps = self.transports.all_snapshots();
        for tr in &transport_snaps {
            overall = overall.max(tr.grade);
            if tr.grade >= HealthGrade::Degraded {
                findings.push(format!(
                    "transport `{}` grade={:?} phase={:?} route={:?}",
                    tr.endpoint, tr.grade, tr.phase, tr.preferred_route
                ));
            }
        }

        let bulkhead_snaps = self.bulkheads.all_snapshots();
        for bh in &bulkhead_snaps {
            overall = overall.max(bh.grade);
            if bh.grade >= HealthGrade::Degraded {
                findings.push(format!(
                    "bulkhead `{}` saturated ({}/{} active, {} queued)",
                    bh.partition, bh.in_flight, bh.max_concurrent, bh.queued
                ));
            }
        }

        // 3. Optional SQLite storage, schema drift, lease sweeping, and dead-letter maintenance.
        let mut sqlite_health = None;
        let mut schema_posture = None;
        let mut queue_backlog = None;
        let mut dead_letters = None;
        let mut sweep_report = None;

        if let Some(db) = conn.as_deref_mut() {
            if allow_db_remediation {
                let sweep = self.sweeper.sweep_once(db)?;
                if sweep.total_repairs() > 0 {
                    remediations.push(RemediationAction::SweptStaleLeasesAndOrphans {
                        repairs: sweep.total_repairs(),
                    });
                }
                sweep_report = Some(sweep);

                let purged = self.dlq.purge_expired_terminal(db)?;
                if purged > 0 {
                    remediations.push(RemediationAction::PurgedExpiredDeadLetters {
                        purged_count: purged,
                    });
                }
            }

            let sql_rep = self.wal_supervisor.run_maintenance_audit(
                db,
                self.cfg.routine_integrity_depth,
                allow_db_remediation,
                self.cfg.allow_blocking_wal_truncate,
            )?;
            overall = overall.max(sql_rep.grade);
            if let Some(cp) = sql_rep.checkpoint
                && cp.checkpointed_frames > 0
            {
                remediations.push(RemediationAction::AdaptiveWalCheckpoint {
                    mode: cp.mode.pragma_keyword().to_owned(),
                    checkpointed_frames: cp.checkpointed_frames,
                });
            }
            findings.extend(sql_rep.recommendations.iter().cloned());
            sqlite_health = Some(sql_rep);

            let drift = verify_agent_schema_posture(db)?;
            // Only flag missing tables on initialized DBs (`user_version > 0`).
            if drift.user_version > 0 && !drift.healthy {
                overall = overall.max(HealthGrade::Degraded);
                findings.push(format!(
                    "SQLite schema drift detected on v{}: missing_tables={:?}, missing_cols={:?}",
                    drift.user_version, drift.missing_tables, drift.missing_columns
                ));
            }
            schema_posture = Some(drift);

            let backlog = self.sweeper.inspect_backlog(db)?;
            overall = overall.max(backlog.grade);
            queue_backlog = Some(backlog);

            let dlq_sum = self.dlq.summary(db)?;
            if dlq_sum.active_quarantined > 0 {
                overall = overall.max(HealthGrade::Degraded);
                findings.push(format!(
                    "{} quarantined item(s) in reliability_dead_letters awaiting review/replay",
                    dlq_sum.active_quarantined
                ));
            }
            dead_letters = Some(dlq_sum);

            if allow_db_remediation {
                self.history
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_db_remediation_mono_ms = Some(now_mono_ms);
            }
        }

        {
            let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
            h.total_passes += 1;
            h.total_remediations += remediations.len() as u64;
            for rem in &remediations {
                let key = match rem {
                    RemediationAction::AdaptiveWalCheckpoint { .. } => "wal_checkpoint",
                    RemediationAction::SweptStaleLeasesAndOrphans { .. } => "lease_sweep",
                    RemediationAction::CancelledDeadlockedTasks { .. } => "cancel_deadlock",
                    RemediationAction::ReapedExpiredSubprocesses { .. } => "reap_subprocess",
                    RemediationAction::EvictedIdleCircuitBreakers { .. } => "evict_breakers",
                    RemediationAction::PurgedExpiredDeadLetters { .. } => "purge_dlq",
                };
                *h.remediation_counts.entry(key.to_owned()).or_insert(0) += 1;
            }
        }

        Ok(SystemDiagnosticsBundle {
            overall_grade: overall,
            sqlite_health,
            schema_posture,
            queue_backlog,
            dead_letters,
            sweep_report,
            circuits: circuit_snaps,
            transports: transport_snaps,
            bulkheads: bulkhead_snaps,
            watchdog: watchdog_report,
            wait_graph_cycles: wait_cycles,
            reaped_subprocesses: reaped,
            remediations_applied: remediations,
            findings,
            generated_at_ms: wall_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;
    use crate::store::Store;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn self_healing_engine_aggregates_posture_and_heals_stalled_tasks_and_orphan_outbox() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("diag_agent.db");
        let _store = Store::open(&db_path)?;
        let mut conn = Connection::open(&db_path)?;

        let base_ms = 1_766_660_000_000i64;
        let clock = Arc::new(ManualClock::new(base_ms));
        let engine = SelfHealingDiagnosticsEngine::with_clock(
            SelfHealingConfig {
                min_remediation_interval: Duration::from_secs(30),
                ..SelfHealingConfig::default()
            },
            clock.clone(),
        );

        // Seed an orphaned pending outbox row + a deadlocked task + an expired subprocess lease.
        conn.execute(
            "INSERT INTO outbound_deliveries (
                delivery_id, kind, payload_json, status, created_at_ms, updated_at_ms
             ) VALUES ('outbox_diag_1', 'chat_reply', '{\"text\":\"ping\"}', 'pending', ?1, ?1)",
            [base_ms],
        )?;
        let task_tok = CancellationToken::new();
        let _hung = engine.watchdog.register(
            "stalled-worker-1",
            "subagents",
            "awaiting_mcp",
            Some(Duration::from_secs(20)),
            Some(task_tok.clone()),
        );
        let sub_tok = CancellationToken::new();
        engine.subprocesses.register_lease(
            "sub_proc_1",
            Some(9999),
            "acp",
            Duration::from_secs(10),
            sub_tok.clone(),
        );

        clock.advance(Duration::from_secs(25));
        let bundle = engine.evaluate_and_heal(Some(&mut conn))?;
        assert_eq!(bundle.overall_grade, HealthGrade::Tripped);
        assert!(task_tok.is_cancelled());
        assert!(sub_tok.is_cancelled());
        assert_eq!(
            bundle
                .sweep_report
                .as_ref()
                .map(|s| s.orphaned_outbox_wakeups_synthesized),
            Some(1)
        );
        assert!(bundle.remediations_applied.len() >= 3);
        Ok(())
    }
}
