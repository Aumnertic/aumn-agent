//! Deterministic 3-Way State Reconciler & Repair Executor (`TrilogyStateHealer`).
//!
//! Transforms a [`DriftAuditReport`] into an ordered [`ReconciliationPlan`] (`dry_run` previewable)
//! and executes idempotent cross-service healing operations with SQLite audit journaling.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::drift_detector::{
    AuthorityDomainPolicy, DriftAnomaly, DriftAuditReport, ThreeWayWorldSnapshot,
};
use crate::store::now_ms;
use crate::trilogy_federation::inbox_to_cal::{ClusterLifecycleState, CompilerLedgerStore};
use crate::trilogy_federation::transport::{
    CausalTraceContext, TrilogyDualClient,
};

const HEALER_AUDIT_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS trilogy_reconciliation_runs (
    run_id              TEXT PRIMARY KEY,
    trace_id            TEXT NOT NULL,
    dry_run             INTEGER NOT NULL,
    anomalies_found     INTEGER NOT NULL,
    repairs_succeeded   INTEGER NOT NULL,
    repairs_failed      INTEGER NOT NULL,
    report_json         TEXT NOT NULL,
    executed_at_ms      INTEGER NOT NULL
);
";

/// Concrete repair step planned for a single [`DriftAnomaly`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "repair_op", rename_all = "snake_case")]
pub enum ReconciliationRepairStep {
    /// Dismiss a tentative `aumn-cal` proposal whose originating `aumn-hub` conversation was muted.
    DismissMutedCalProposal {
        cluster_id: String,
        cal_event_id: String,
        cal_version: i64,
        hub_conversation: String,
    },
    /// Fast-forward local `DraftProposalCluster` in `agent.db` to match `aumn-cal`'s authoritative schedule.
    SyncLocalClusterFromCal {
        cluster_id: String,
        new_state: ClusterLifecycleState,
        new_version: i64,
        new_start_ms: i64,
        new_end_ms: i64,
    },
    /// Mark a dangling `DraftProposalCluster` cancelled locally after its `aumn-cal` entity was purged.
    RetireDanglingCluster {
        cluster_id: String,
        missing_cal_entity_id: String,
    },
    /// Push an active `agent.db` `WaitingOnTrackerDraft` to `aumn-cal` `/v1/tracking/sync`.
    ReMirrorTrackerToCal {
        item_id: String,
    },
    /// Close stale local waiting-on tracker / cluster whose linked `aumn-cal` todo reached `"done"`.
    CloseResolvedAgentState {
        cal_todo_id: String,
        tracker_id: Option<String>,
        cluster_id: Option<String>,
    },
    /// Rewind local `FederationCursorStore` watermark to `remote_latest_id` after hub DB reset.
    RewindSkewedHubCursor {
        stream_key: String,
        from_cursor: i64,
        to_cursor: i64,
    },
    /// Flush pending `POST /v1/consumers/{id}/ack` to `aumn-hub`.
    SyncHubCursorAck {
        consumer_id: String,
        cursor_id: i64,
    },
    /// Requeue dead-lettered federation outbox items and trigger an immediate replay flush.
    RequeueAndDrainDeadLetters {
        count: usize,
    },
}

/// Planned reconciliation run (safe to inspect in `dry_run` mode before applying).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconciliationPlan {
    pub plan_id: String,
    pub steps: Vec<(AuthorityDomainPolicy, ReconciliationRepairStep)>,
}

/// Execution receipt produced by [`TrilogyStateHealer::reconcile`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconciliationExecutionReport {
    pub run_id: String,
    pub dry_run: bool,
    pub anomalies_found: usize,
    pub planned_steps: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub step_outcomes: Vec<StepExecutionDetail>,
    pub executed_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepExecutionDetail {
    pub index: usize,
    pub policy: AuthorityDomainPolicy,
    pub step: ReconciliationRepairStep,
    pub applied: bool,
    pub ok: bool,
    pub note: String,
}

/// 3-Way State Healer & SQLite Audit Journal.
#[derive(Clone)]
pub struct TrilogyStateHealer {
    client: TrilogyDualClient,
    ledger: CompilerLedgerStore,
    audit_conn: Arc<Mutex<Connection>>,
    auto_requeue_dead_letters: bool,
}

impl TrilogyStateHealer {
    pub fn new(client: TrilogyDualClient, ledger: CompilerLedgerStore) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::with_connection(client, ledger, conn)
    }

    pub fn open_with_db_path(
        client: TrilogyDualClient,
        ledger: CompilerLedgerStore,
        db_path: impl AsRef<Path>,
    ) -> Result<Self> {
        let conn = Connection::open(db_path.as_ref())?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5_000)?;
        Self::with_connection(client, ledger, conn)
    }

    pub fn with_connection(
        client: TrilogyDualClient,
        ledger: CompilerLedgerStore,
        conn: Connection,
    ) -> Result<Self> {
        conn.execute_batch(HEALER_AUDIT_SCHEMA_SQL)
            .context("init trilogy_reconciliation_runs schema")?;
        Ok(Self {
            client,
            ledger,
            audit_conn: Arc::new(Mutex::new(conn)),
            auto_requeue_dead_letters: true,
        })
    }

    /// Compile a deterministic [`ReconciliationPlan`] from a [`DriftAuditReport`].
    pub fn build_plan(&self, audit: &DriftAuditReport) -> ReconciliationPlan {
        let mut steps = Vec::with_capacity(audit.anomalies.len());

        for anomaly in &audit.anomalies {
            let policy = anomaly.authority_policy();
            let step = match anomaly {
                DriftAnomaly::OrphanedProposalFromMutedConversation {
                    cluster_id,
                    cal_event_id,
                    cal_version,
                    hub_source,
                    hub_conversation_id,
                } => Some(ReconciliationRepairStep::DismissMutedCalProposal {
                    cluster_id: cluster_id.clone(),
                    cal_event_id: cal_event_id.clone(),
                    cal_version: *cal_version,
                    hub_conversation: format!("{hub_source}:{hub_conversation_id}"),
                }),
                DriftAnomaly::ClusterStateDivergedFromCal {
                    cluster_id,
                    remote_cal_status,
                    remote_version,
                    remote_start_ms,
                    remote_end_ms,
                    ..
                } => Some(ReconciliationRepairStep::SyncLocalClusterFromCal {
                    cluster_id: cluster_id.clone(),
                    new_state: match remote_cal_status.as_str() {
                        "confirmed" => ClusterLifecycleState::Confirmed,
                        "cancelled" => ClusterLifecycleState::Cancelled,
                        "dismissed" => ClusterLifecycleState::DismissedTombstone,
                        _ => ClusterLifecycleState::DraftTentative,
                    },
                    new_version: *remote_version,
                    new_start_ms: *remote_start_ms,
                    new_end_ms: *remote_end_ms,
                }),
                DriftAnomaly::DanglingCalEntityReference {
                    cluster_id,
                    missing_cal_entity_id,
                    ..
                } => Some(ReconciliationRepairStep::RetireDanglingCluster {
                    cluster_id: cluster_id.clone(),
                    missing_cal_entity_id: missing_cal_entity_id.clone(),
                }),
                DriftAnomaly::WaitingTrackerMissingOnCalBoard { item_id, .. } => {
                    Some(ReconciliationRepairStep::ReMirrorTrackerToCal {
                        item_id: item_id.clone(),
                    })
                }
                DriftAnomaly::CompletedCalTodoWithStaleAgentState {
                    cal_todo_id,
                    stale_tracker_id,
                    stale_cluster_id,
                    ..
                } => Some(ReconciliationRepairStep::CloseResolvedAgentState {
                    cal_todo_id: cal_todo_id.clone(),
                    tracker_id: stale_tracker_id.clone(),
                    cluster_id: stale_cluster_id.clone(),
                }),
                DriftAnomaly::HubCursorAheadOfRemoteHead {
                    stream_key,
                    local_committed_cursor,
                    remote_latest_id,
                } => Some(ReconciliationRepairStep::RewindSkewedHubCursor {
                    stream_key: stream_key.clone(),
                    from_cursor: *local_committed_cursor,
                    to_cursor: *remote_latest_id,
                }),
                DriftAnomaly::HubCursorAckLag {
                    consumer_id,
                    local_committed_cursor,
                    ..
                } => Some(ReconciliationRepairStep::SyncHubCursorAck {
                    consumer_id: consumer_id.clone(),
                    cursor_id: *local_committed_cursor,
                }),
                DriftAnomaly::DeadLetterOutboxBacklog { dead_letter_count } => self
                    .auto_requeue_dead_letters
                    .then_some(ReconciliationRepairStep::RequeueAndDrainDeadLetters {
                        count: *dead_letter_count,
                    }),
            };

            if let Some(s) = step {
                steps.push((policy, s));
            }
        }

        ReconciliationPlan {
            plan_id: format!("rplan_{}", Uuid::now_v7().simple()),
            steps,
        }
    }

    /// Execute (or dry-run preview) a 3-way reconciliation repair plan and journal the audit receipt.
    pub async fn execute_plan(
        &self,
        audit: &DriftAuditReport,
        plan: &ReconciliationPlan,
        world: &ThreeWayWorldSnapshot,
        dry_run: bool,
        trace: &CausalTraceContext,
    ) -> Result<ReconciliationExecutionReport> {
        let exec_now = now_ms();
        let run_id = format!("rrun_{}", Uuid::now_v7().simple());
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut outcomes = Vec::with_capacity(plan.steps.len());

        for (index, (policy, step)) in plan.steps.iter().enumerate() {
            if dry_run {
                outcomes.push(StepExecutionDetail {
                    index,
                    policy: *policy,
                    step: step.clone(),
                    applied: false,
                    ok: true,
                    note: "dry-run preview (not applied)".to_owned(),
                });
                continue;
            }

            match self.apply_one_step(step, world, exec_now, trace).await {
                Ok(note) => {
                    succeeded += 1;
                    outcomes.push(StepExecutionDetail {
                        index,
                        policy: *policy,
                        step: step.clone(),
                        applied: true,
                        ok: true,
                        note,
                    });
                }
                Err(err) => {
                    failed += 1;
                    outcomes.push(StepExecutionDetail {
                        index,
                        policy: *policy,
                        step: step.clone(),
                        applied: true,
                        ok: false,
                        note: format!("{err:#}"),
                    });
                }
            }
        }

        let report = ReconciliationExecutionReport {
            run_id: run_id.clone(),
            dry_run,
            anomalies_found: audit.anomalies.len(),
            planned_steps: plan.steps.len(),
            succeeded,
            failed,
            step_outcomes: outcomes,
            executed_at_ms: exec_now,
        };

        let report_str = serde_json::to_string(&report)?;
        self.audit_conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_reconciliation_runs (
                run_id, trace_id, dry_run, anomalies_found, repairs_succeeded, repairs_failed, report_json, executed_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                run_id,
                trace.trace_id,
                i64::from(dry_run),
                report.anomalies_found as i64,
                report.succeeded as i64,
                report.failed as i64,
                report_str,
                exec_now,
            ],
        )?;

        Ok(report)
    }

    async fn apply_one_step(
        &self,
        step: &ReconciliationRepairStep,
        world: &ThreeWayWorldSnapshot,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<String> {
        match step {
            ReconciliationRepairStep::DismissMutedCalProposal {
                cluster_id,
                cal_event_id,
                cal_version,
                hub_conversation,
            } => {
                if self.client.config().cal.enabled {
                    let _ = self
                        .client
                        .transition_cal_event_resilient(
                            cal_event_id,
                            "dismiss",
                            *cal_version,
                            None,
                            Some(&format!("originating hub conversation `{hub_conversation}` muted")),
                            Some(format!("heal_mute:{cal_event_id}:v{cal_version}")),
                            trace,
                        )
                        .await?;
                }
                self.ledger.mark_cluster_dismissed(cluster_id, 30 * 86_400_000, now_ms)?;
                Ok(format!("dismissed proposal `{cal_event_id}` and tombstoned `{cluster_id}`"))
            }
            ReconciliationRepairStep::SyncLocalClusterFromCal {
                cluster_id,
                new_state,
                new_version,
                new_start_ms,
                new_end_ms,
            } => {
                if let Some(mut cluster) = self.ledger.get_cluster(cluster_id)? {
                    cluster.state = *new_state;
                    cluster.cal_entity_version = Some(*new_version);
                    cluster.start_at_ms = *new_start_ms;
                    cluster.end_at_ms = *new_end_ms;
                    self.ledger.upsert_cluster(&cluster)?;
                }
                Ok(format!("synced local cluster `{cluster_id}` to v{new_version}"))
            }
            ReconciliationRepairStep::RetireDanglingCluster {
                cluster_id,
                missing_cal_entity_id,
            } => {
                if let Some(mut cluster) = self.ledger.get_cluster(cluster_id)? {
                    cluster.state = ClusterLifecycleState::Cancelled;
                    self.ledger.upsert_cluster(&cluster)?;
                }
                Ok(format!("retired dangling cluster `{cluster_id}` (`{missing_cal_entity_id}`)"))
            }
            ReconciliationRepairStep::ReMirrorTrackerToCal { item_id } => {
                if let Some(wt) = world
                    .agent_waiting_trackers
                    .iter()
                    .find(|w| &w.item_id == item_id)
                    && self.client.config().cal.enabled
                {
                    let _ = self
                        .client
                        .sync_cal_tracking_resilient(
                            wt.to_cal_tracking_sync_json(),
                            item_id,
                            Some(format!("heal_mirror:{item_id}:{now_ms}")),
                            trace,
                        )
                        .await?;
                }
                Ok(format!("re-mirrored waiting tracker `{item_id}` to aumn-cal"))
            }
            ReconciliationRepairStep::CloseResolvedAgentState {
                cal_todo_id,
                tracker_id,
                cluster_id,
            } => {
                if let Some(tid) = tracker_id {
                    let _ = self.ledger.resolve_waiting_tracker(tid, "completed", now_ms)?;
                }
                if let Some(cid) = cluster_id
                    && let Some(mut cluster) = self.ledger.get_cluster(cid)?
                {
                    cluster.state = ClusterLifecycleState::Confirmed;
                    self.ledger.upsert_cluster(&cluster)?;
                }
                Ok(format!("closed resolved agent state for completed todo `{cal_todo_id}`"))
            }
            ReconciliationRepairStep::RewindSkewedHubCursor {
                stream_key,
                from_cursor,
                to_cursor,
            } => {
                self.client.cursors().force_rewind_or_heal(
                    stream_key,
                    *to_cursor,
                    "3-way reconciler healed cursor ahead of remote head",
                    Some(&trace.trace_id),
                    now_ms,
                )?;
                Ok(format!("rewound `{stream_key}` from {from_cursor} -> {to_cursor}"))
            }
            ReconciliationRepairStep::SyncHubCursorAck {
                consumer_id,
                cursor_id,
            } => {
                if self.client.config().hub.enabled {
                    let _ = self
                        .client
                        .ack_hub_cursor_resilient(consumer_id, *cursor_id, None, None, trace)
                        .await?;
                }
                Ok(format!("acked aumn-hub cursor `{consumer_id}` up to {cursor_id}"))
            }
            ReconciliationRepairStep::RequeueAndDrainDeadLetters { count } => {
                let requeued = self.client.outbox().requeue_dead_letters(None, None, now_ms)?;
                let drained = self.client.flush_outbox_once("state_healer", 50).await?;
                Ok(format!(
                    "requeued {requeued}/{count} dead-letters; delivered {}",
                    drained.delivered
                ))
            }
        }
    }

    pub fn recent_runs(&self, limit: usize) -> Result<Vec<ReconciliationExecutionReport>> {
        let guard = self.audit_conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = guard.prepare_cached(
            "SELECT report_json FROM trilogy_reconciliation_runs ORDER BY executed_at_ms DESC LIMIT ?1",
        )?;
        let mut out = Vec::new();
        for row in stmt.query_map([limit.clamp(1, 100) as i64], |r| r.get::<_, String>(0))? {
            if let Ok(rep) = serde_json::from_str::<ReconciliationExecutionReport>(&row?) {
                out.push(rep);
            }
        }
        Ok(out)
    }
}
