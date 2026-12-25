use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::workflow_graph::checkpoint_store::{
    AutoCheckpointObserver, CheckpointFilter, CheckpointId, CheckpointRecord,
    CheckpointRetentionPolicy, CheckpointStore, InMemoryCheckpointStore, SqliteCheckpointStore,
};
use crate::workflow_graph::error::{ExecutionError, WorkflowError, WorkflowResult};
use crate::workflow_graph::event_journal::{
    EventJournal, InMemoryEventJournal, JournalEventPayload, JournalSuperstepObserver,
    JournalVerificationReport, SqliteEventJournal,
};
use crate::workflow_graph::graph::CompiledGraph;
use crate::workflow_graph::pregel::{
    ExecutionConfig, PendingInterrupt, WorkflowExecutionReport, WorkflowRunCheckpoint,
};
use crate::workflow_graph::types::{
    NodeId, RunId, RunStatus, StateFingerprint, SuperstepIndex, TypedState, WorkflowId,
    canonicalize_json,
};

/// Consolidated diagnostic & audit view of a durable workflow run across both
/// its checkpoint lineage and cryptographic event-sourced journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DurableRunSummary {
    pub workflow_id: WorkflowId,
    pub run_id: RunId,
    pub thread_id: String,
    pub status: RunStatus,
    pub latest_checkpoint_id: CheckpointId,
    pub latest_superstep: SuperstepIndex,
    pub checkpoint_count: usize,
    pub journal_event_count: usize,
    pub journal_verification: JournalVerificationReport,
    pub pending_interrupt: Option<PendingInterrupt>,
    pub state_fingerprint: StateFingerprint,
}

/// Helper context enabling node handlers to execute deterministic memoized side effects
/// backed by the run's `EventJournal`. On replay or crash recovery, previously recorded
/// results for `(run_id, superstep, node_id, effect_key)` are returned without re-invoking I/O.
#[derive(Clone)]
pub struct DeterministicSideEffectRecorder {
    journal: Arc<dyn EventJournal>,
}

impl DeterministicSideEffectRecorder {
    pub fn new(journal: Arc<dyn EventJournal>) -> Self {
        Self { journal }
    }

    pub async fn run_or_replay<I, O, F, Fut>(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        effect_key: &str,
        input: &I,
        operation: F,
    ) -> WorkflowResult<O>
    where
        I: Serialize,
        O: Serialize + serde::de::DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = WorkflowResult<O>>,
    {
        if let Some(cached) = self
            .journal
            .lookup_side_effect(run_id, superstep, node_id, effect_key)?
        {
            let decoded = serde_json::from_value::<O>(cached)?;
            return Ok(decoded);
        }

        let input_json = canonicalize_json(&serde_json::to_value(input)?);
        let input_bytes = serde_json::to_vec(&input_json)?;
        let mut hasher = Sha256::new();
        hasher.update(&input_bytes);
        let mut digest_hex = String::with_capacity(64);
        for b in hasher.finalize() {
            let _ = write!(&mut digest_hex, "{b:02x}");
        }

        let fresh_out = operation().await?;
        let output_value = serde_json::to_value(&fresh_out)?;
        self.journal.append(
            run_id,
            superstep,
            JournalEventPayload::SideEffectMemoized {
                node_id: node_id.clone(),
                effect_key: effect_key.to_owned(),
                input_digest: digest_hex,
                output_value,
            },
        )?;
        Ok(fresh_out)
    }
}

/// Crash-recoverable durable workflow execution coordinator binding a `CompiledGraph<S>`
/// to a `CheckpointStore` and hash-chained `EventJournal`.
pub struct DurableWorkflowRunner<S: TypedState = Value> {
    graph: CompiledGraph<S>,
    checkpoints: Arc<dyn CheckpointStore>,
    journal: Arc<dyn EventJournal>,
    retention_policy: Option<CheckpointRetentionPolicy>,
    verify_journal_before_resume: bool,
}

impl<S: TypedState> DurableWorkflowRunner<S> {
    pub fn new(
        graph: CompiledGraph<S>,
        checkpoints: Arc<dyn CheckpointStore>,
        journal: Arc<dyn EventJournal>,
    ) -> Self {
        Self {
            graph,
            checkpoints,
            journal,
            retention_policy: None,
            verify_journal_before_resume: true,
        }
    }

    /// Opens a durable runner backed by on-disk SQLite tables in `db_path`.
    pub fn open_sqlite(graph: CompiledGraph<S>, db_path: impl AsRef<Path>) -> WorkflowResult<Self> {
        let ckpt = Arc::new(SqliteCheckpointStore::open_path(db_path.as_ref())?);
        let jrnl = Arc::new(SqliteEventJournal::open_path(db_path.as_ref())?);
        Ok(Self::new(graph, ckpt, jrnl))
    }

    /// Creates an ephemeral in-memory durable runner for fast deterministic testing.
    pub fn new_in_memory(graph: CompiledGraph<S>) -> Self {
        Self::new(
            graph,
            Arc::new(InMemoryCheckpointStore::new()),
            Arc::new(InMemoryEventJournal::new()),
        )
    }

    pub fn with_retention_policy(mut self, policy: CheckpointRetentionPolicy) -> Self {
        self.retention_policy = Some(policy);
        self
    }

    pub fn with_verify_journal_before_resume(mut self, verify: bool) -> Self {
        self.verify_journal_before_resume = verify;
        self
    }

    pub fn graph(&self) -> &CompiledGraph<S> {
        &self.graph
    }

    pub fn checkpoint_store(&self) -> &Arc<dyn CheckpointStore> {
        &self.checkpoints
    }

    pub fn event_journal(&self) -> &Arc<dyn EventJournal> {
        &self.journal
    }

    pub fn side_effect_recorder(&self) -> DeterministicSideEffectRecorder {
        DeterministicSideEffectRecorder::new(Arc::clone(&self.journal))
    }

    /// Launches a new durable run under `thread_id`, persisting superstep-0 genesis state,
    /// streaming every superstep checkpoint and hash-chained journal event, and sealing the
    /// terminal or interrupted checkpoint with full `barrier_progress` fidelity.
    pub async fn start_run(
        &self,
        thread_id: impl Into<String>,
        initial_state: S,
        mut config: ExecutionConfig,
    ) -> WorkflowResult<WorkflowExecutionReport<S>> {
        let thread = thread_id.into();
        let plan = self.graph.plan();

        let mut seed_registry = plan.channel_prototype.clone();
        seed_registry.seed_from_typed_state(&initial_state)?;
        let initial_view = seed_registry.snapshot_view(SuperstepIndex::ZERO);
        let initial_frontier = plan.resolve_initial_frontier(&initial_view).await?;

        let genesis_ckpt = WorkflowRunCheckpoint {
            workflow_id: plan.workflow_id.clone(),
            run_id: config.run_id.clone(),
            next_superstep: SuperstepIndex::ZERO,
            frontier: initial_frontier,
            barrier_progress: std::collections::BTreeMap::new(),
            registry_checkpoint: seed_registry.export_checkpoint(),
            status: RunStatus::Pending,
            pending_interrupt: None,
        };
        let genesis_record = CheckpointRecord::new(&thread, None, genesis_ckpt.clone())
            .with_tag("genesis");
        let genesis_id = genesis_record.checkpoint_id.clone();
        self.checkpoints.save(&genesis_record)?;

        let mut auto_ckpt = AutoCheckpointObserver::new(
            Arc::clone(&self.checkpoints),
            thread.clone(),
            plan.workflow_id.clone(),
        )
        .with_initial_parent(Some(genesis_id));
        if let Some(policy) = self.retention_policy {
            auto_ckpt = auto_ckpt.with_retention(policy);
        }
        let auto_ckpt_arc = Arc::new(auto_ckpt);
        let journal_obs = Arc::new(JournalSuperstepObserver::new(Arc::clone(&self.journal)));

        config = config
            .with_observer(auto_ckpt_arc.clone())
            .with_observer(journal_obs);

        let report = self
            .graph
            .resume_from_checkpoint(genesis_ckpt, config)
            .await?;

        // Persist the authoritative final/interrupted checkpoint (preserving barrier_progress & pending_interrupt).
        let parent_id = auto_ckpt_arc.last_saved_id();
        let mut terminal_rec =
            CheckpointRecord::new(&thread, parent_id, report.checkpoint.clone());
        if report.status == RunStatus::Completed {
            terminal_rec = terminal_rec.with_tag("terminal");
        } else if report.status == RunStatus::Interrupted {
            terminal_rec = terminal_rec.with_tag("interrupted");
            if let Some(intr) = &report.checkpoint.pending_interrupt {
                self.journal.append(
                    &report.run_id,
                    intr.superstep,
                    JournalEventPayload::HumanInterruptRaised {
                        interrupt_id: intr.interrupt_id.clone(),
                        node_id: intr.node_id.clone(),
                        prompt: intr.prompt.clone(),
                        payload: intr.payload.clone(),
                    },
                )?;
            }
        }
        self.checkpoints.save(&terminal_rec)?;

        Ok(report)
    }

    /// Recovers and resumes an incomplete or interrupted run from its latest persisted checkpoint,
    /// validating both checkpoint SHA-256 integrity and event journal hash-chain continuity.
    pub async fn recover_run(
        &self,
        run_id: &RunId,
        mut config: ExecutionConfig,
    ) -> WorkflowResult<WorkflowExecutionReport<S>> {
        if self.verify_journal_before_resume {
            let verification = self.journal.verify_chain(run_id)?;
            if !verification.intact {
                return Err(WorkflowError::persistence(format!(
                    "refusing to recover run `{run_id}` due to tampered journal: {}",
                    verification
                        .failure_reason
                        .unwrap_or_else(|| "unknown chain error".to_owned())
                )));
            }
        }

        let latest = self.checkpoints.latest_for_run(run_id)?.ok_or_else(|| {
            WorkflowError::execution(ExecutionError::PersistenceFailed {
                message: format!("no durable checkpoint found for run `{run_id}`"),
            })
        })?;
        latest.verify_integrity()?;

        let thread = latest.thread_id.clone();
        let parent_id = Some(latest.checkpoint_id.clone());

        let mut auto_ckpt = AutoCheckpointObserver::new(
            Arc::clone(&self.checkpoints),
            thread.clone(),
            self.graph.workflow_id().clone(),
        )
        .with_initial_parent(parent_id);
        if let Some(policy) = self.retention_policy {
            auto_ckpt = auto_ckpt.with_retention(policy);
        }
        let auto_ckpt_arc = Arc::new(auto_ckpt);
        let journal_obs = Arc::new(JournalSuperstepObserver::new(Arc::clone(&self.journal)));

        config = config
            .with_run_id(run_id.clone())
            .with_observer(auto_ckpt_arc.clone())
            .with_observer(journal_obs);

        let report = self
            .graph
            .resume_from_checkpoint(latest.run_checkpoint, config)
            .await?;

        let final_rec = CheckpointRecord::new(
            &thread,
            auto_ckpt_arc.last_saved_id(),
            report.checkpoint.clone(),
        )
        .with_tag(if report.status == RunStatus::Completed {
            "recovered_terminal"
        } else {
            "recovered_interrupted"
        });
        self.checkpoints.save(&final_rec)?;

        Ok(report)
    }

    /// Steps a durable run forward by exactly one superstep and persists the new checkpoint.
    pub async fn step_durable_once(
        &self,
        run_id: &RunId,
        mut config: ExecutionConfig,
    ) -> WorkflowResult<CheckpointRecord> {
        let latest = self.checkpoints.latest_for_run(run_id)?.ok_or_else(|| {
            WorkflowError::persistence(format!("no checkpoint found for run `{run_id}`"))
        })?;
        latest.verify_integrity()?;

        let journal_obs = Arc::new(JournalSuperstepObserver::new(Arc::clone(&self.journal)));
        config = config.with_run_id(run_id.clone()).with_observer(journal_obs);

        let outcome = self
            .graph
            .step_once(latest.run_checkpoint, config)
            .await?;
        let mut tags = BTreeSet::new();
        if outcome.checkpoint.status == RunStatus::Completed {
            tags.insert("terminal".to_owned());
        }
        let mut next_rec = CheckpointRecord::new(
            &latest.thread_id,
            Some(latest.checkpoint_id),
            outcome.checkpoint,
        );
        next_rec.tags = tags;
        self.checkpoints.save(&next_rec)?;
        Ok(next_rec)
    }

    /// Produces a unified audit summary of a persisted run.
    pub fn inspect_run(&self, run_id: &RunId) -> WorkflowResult<DurableRunSummary> {
        let checkpoints = self.checkpoints.list(&CheckpointFilter {
            run_id: Some(run_id.clone()),
            ..Default::default()
        })?;
        let latest = self.checkpoints.latest_for_run(run_id)?.ok_or_else(|| {
            WorkflowError::persistence(format!("run `{run_id}` not found in checkpoint store"))
        })?;
        let events = self.journal.read_events(run_id, 1)?;
        let verification = self.journal.verify_chain(run_id)?;

        Ok(DurableRunSummary {
            workflow_id: latest.workflow_id,
            run_id: run_id.clone(),
            thread_id: latest.thread_id,
            status: latest.status,
            latest_checkpoint_id: latest.checkpoint_id,
            latest_superstep: latest.superstep,
            checkpoint_count: checkpoints.len(),
            journal_event_count: events.len(),
            journal_verification: verification,
            pending_interrupt: latest.run_checkpoint.pending_interrupt,
            state_fingerprint: latest.state_fingerprint,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::graph::StateGraph;
    use crate::workflow_graph::registry::RoutingDirective;
    use crate::workflow_graph::types::NodeMetadata;
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct PipelineState {
        counter: u32,
        external_ticket: Option<String>,
        done: bool,
    }

    #[tokio::test]
    async fn sqlite_durable_runner_persists_hash_chained_journal_and_recovers_mid_run() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("workflow_durable.sqlite");

        let side_effect_calls = Arc::new(AtomicUsize::new(0));
        let journal = Arc::new(SqliteEventJournal::open_path(&db_path).unwrap());
        let checkpoints = Arc::new(SqliteCheckpointStore::open_path(&db_path).unwrap());
        let recorder = DeterministicSideEffectRecorder::new(journal.clone());

        let mut builder = StateGraph::<PipelineState>::new("durable_order_flow").unwrap();
        let calls_clone = side_effect_calls.clone();
        let rec_clone = recorder.clone();
        builder
            .add_node("reserve_ticket", move |mut st, req| {
                let calls = calls_clone.clone();
                let rec = rec_clone.clone();
                async move {
                    let ticket: String = rec
                        .run_or_replay(
                            &req.run_id,
                            req.superstep,
                            &req.node_id,
                            "create_ticket_rpc",
                            &st.counter,
                            || async {
                                calls.fetch_add(1, Ordering::SeqCst);
                                Ok("TKT-9001".to_owned())
                            },
                        )
                        .await?;
                    st.counter += 1;
                    st.external_ticket = Some(ticket);
                    Ok(st)
                }
            })
            .unwrap();

        builder
            .add_directive_node("approval_gate", NodeMetadata::default(), |mut st, _req| async move {
                st.counter += 1;
                if !st.done {
                    st.done = true;
                    return Ok((
                        st,
                        RoutingDirective::RequestInterrupt {
                            interrupt_id: "mgr_signoff".to_owned(),
                            prompt: "Sign off ticket?".to_owned(),
                            payload: json!({"ticket": "TKT-9001"}),
                        },
                    ));
                }
                Ok((st, RoutingDirective::FollowGraphEdges))
            })
            .unwrap();

        builder
            .add_node("finalize", |mut st, _req| async move {
                st.counter += 10;
                Ok(st)
            })
            .unwrap();

        builder
            .add_entry_edge("reserve_ticket")
            .unwrap()
            .add_edge("reserve_ticket", "approval_gate")
            .unwrap()
            .add_edge("approval_gate", "finalize")
            .unwrap()
            .add_finish_edge("finalize")
            .unwrap();

        let compiled = builder.compile().unwrap();
        let runner = DurableWorkflowRunner::new(compiled.clone(), checkpoints, journal.clone());

        let paused = runner
            .start_run("thread-alpha", PipelineState::default(), ExecutionConfig::default())
            .await
            .unwrap();
        assert_eq!(paused.status, RunStatus::Interrupted);
        assert_eq!(paused.final_state.external_ticket.as_deref(), Some("TKT-9001"));
        assert_eq!(side_effect_calls.load(Ordering::SeqCst), 1);

        // Re-open fresh SQLite connection from disk to simulate full process crash & cold restart!
        let cold_runner = DurableWorkflowRunner::open_sqlite(compiled, &db_path).unwrap();
        let recovered = cold_runner
            .recover_run(&paused.run_id, ExecutionConfig::default())
            .await
            .unwrap();
        assert_eq!(recovered.status, RunStatus::Completed);
        assert_eq!(recovered.final_state.counter, 12);

        // Verify memoized side effect replay returns cached value without invoking closure again.
        let replayed: String = recorder
            .run_or_replay(
                &paused.run_id,
                SuperstepIndex(0),
                &NodeId::user("reserve_ticket").unwrap(),
                "create_ticket_rpc",
                &0u32,
                || async {
                    side_effect_calls.fetch_add(1, Ordering::SeqCst);
                    Ok("SHOULD_NOT_RUN".to_owned())
                },
            )
            .await
            .unwrap();
        assert_eq!(replayed, "TKT-9001");
        assert_eq!(side_effect_calls.load(Ordering::SeqCst), 1);

        let summary = cold_runner.inspect_run(&paused.run_id).unwrap();
        assert!(summary.journal_verification.intact);
        assert!(summary.checkpoint_count >= 3);
        let lineage = cold_runner
            .checkpoint_store()
            .lineage(&summary.latest_checkpoint_id)
            .unwrap();
        assert!(lineage.len() >= 2);
    }
}
