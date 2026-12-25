use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::task::JoinSet;

use crate::workflow_graph::checkpoint_store::CheckpointRecord;
use crate::workflow_graph::durable_runner::DurableWorkflowRunner;
use crate::workflow_graph::error::{WorkflowError, WorkflowResult};
use crate::workflow_graph::event_journal::{EventJournal, JournalEventPayload};
use crate::workflow_graph::pregel::{ExecutionConfig, WorkflowExecutionReport};
use crate::workflow_graph::registry::{
    NodeExecutionOutput, NodeExecutionRequest, RawNodeHandler,
};
use crate::workflow_graph::state_store::GraphStateView;
use crate::workflow_graph::types::{
    NodeId, RunId, RunStatus, StatePatch, SuperstepIndex, TypedState,
};

/// Context packet delivered to a `CompensationHandler` during Saga rollback execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompensationContext {
    pub run_id: RunId,
    pub step_name: String,
    pub forward_node: NodeId,
    pub forward_superstep: SuperstepIndex,
    pub compensation_key: String,
    pub compensation_payload: Value,
    pub failure_reason: String,
    pub attempt: u32,
}

/// Output returned by a successful compensating undo handler.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompensationOutcome {
    pub detail: String,
    /// Optional channel updates cleaning up compensated domain state (e.g., clearing reservation IDs).
    pub rollback_patch: StatePatch,
}

impl CompensationOutcome {
    pub fn ok(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            rollback_patch: StatePatch::new(),
        }
    }

    pub fn with_rollback_patch(mut self, patch: StatePatch) -> Self {
        self.rollback_patch = patch;
        self
    }
}

/// Asynchronous undo handler reversing a previously committed forward Saga step.
#[async_trait]
pub trait CompensationHandler: Send + Sync {
    async fn compensate(&self, ctx: CompensationContext) -> WorkflowResult<CompensationOutcome>;
}

/// Ergonomic async closure adapter for `CompensationHandler`.
pub struct ClosureCompensationHandler<F> {
    func: F,
}

impl<F> ClosureCompensationHandler<F> {
    pub fn new(func: F) -> Self {
        Self { func }
    }
}

#[async_trait]
impl<F, Fut> CompensationHandler for ClosureCompensationHandler<F>
where
    F: Fn(CompensationContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = WorkflowResult<CompensationOutcome>> + Send + 'static,
{
    async fn compensate(&self, ctx: CompensationContext) -> WorkflowResult<CompensationOutcome> {
        (self.func)(ctx).await
    }
}

/// Strategy governing the order in which completed forward steps are compensated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackOrder {
    /// Strict reverse journal sequence order (last-committed, first-compensated).
    #[default]
    ReverseCausalLifo,
    /// Group actions by forward `SuperstepIndex` descending and compensate same-step siblings concurrently.
    ReverseSuperstepWaves,
}

/// Behavior when an individual compensation handler exhausts all retry attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompensationFailureMode {
    /// Log failure in the journal and continue compensating earlier upstream steps.
    #[default]
    ContinueBestEffort,
    /// Halt rollback immediately so a human operator can inspect partial compensation state.
    HaltOnFirstFailure,
}

/// Retry policy applied to individual compensating actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompensationRetryPolicy {
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for CompensationRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(500),
        }
    }
}

impl CompensationRetryPolicy {
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(10);
        let mult = 1u32 << shift;
        self.initial_backoff
            .saturating_mul(mult)
            .min(self.max_backoff)
    }
}

/// Extractor computing the JSON undo payload captured when a forward Saga node succeeds.
pub type CompensationPayloadExtractor =
    Arc<dyn Fn(&GraphStateView, &NodeExecutionOutput) -> Value + Send + Sync>;

/// Node decorator wrapping a forward `RawNodeHandler` so successful execution automatically
/// records a `JournalEventPayload::SagaActionCompleted` undo descriptor in the `EventJournal`.
pub struct SagaForwardNode {
    step_name: String,
    compensation_key: String,
    inner: Arc<dyn RawNodeHandler>,
    journal: Arc<dyn EventJournal>,
    extractor: CompensationPayloadExtractor,
}

impl SagaForwardNode {
    pub fn new<E>(
        step_name: impl Into<String>,
        compensation_key: impl Into<String>,
        inner: Arc<dyn RawNodeHandler>,
        journal: Arc<dyn EventJournal>,
        extractor: E,
    ) -> Self
    where
        E: Fn(&GraphStateView, &NodeExecutionOutput) -> Value + Send + Sync + 'static,
    {
        Self {
            step_name: step_name.into(),
            compensation_key: compensation_key.into(),
            inner,
            journal,
            extractor: Arc::new(extractor),
        }
    }
}

#[async_trait]
impl RawNodeHandler for SagaForwardNode {
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        let output = self.inner.execute(request.clone()).await?;
        let payload = (self.extractor)(&request.state_view, &output);
        self.journal.append(
            &request.run_id,
            request.superstep,
            JournalEventPayload::SagaActionCompleted {
                step_name: self.step_name.clone(),
                node_id: request.node_id,
                compensation_key: self.compensation_key.clone(),
                compensation_context: payload,
            },
        )?;
        Ok(output)
    }
}

/// Execution record of a single compensating undo step during rollback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutedCompensationRecord {
    pub step_name: String,
    pub forward_node: NodeId,
    pub forward_superstep: SuperstepIndex,
    pub compensation_key: String,
    pub attempts_used: u32,
    pub succeeded: bool,
    pub detail: String,
    pub duration_ms: u64,
}

/// High-level outcome classification of a Saga rollback pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SagaRollbackStatus {
    NoCompensationsNeeded,
    FullyCompensated,
    PartiallyCompensated,
}

/// Complete audit report emitted after rolling back a failed workflow run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SagaRollbackReport {
    pub run_id: RunId,
    pub failure_reason: String,
    pub status: SagaRollbackStatus,
    pub records: Vec<ExecutedCompensationRecord>,
    pub consolidated_rollback_patch: StatePatch,
    pub total_duration_ms: u64,
}

#[derive(Debug, Clone)]
struct PendingForwardAction {
    sequence: u64,
    superstep: SuperstepIndex,
    step_name: String,
    node_id: NodeId,
    compensation_key: String,
    payload: Value,
}

/// Distributed Saga compensation registry and deterministic rollback orchestrator.
#[derive(Clone)]
pub struct SagaCoordinator {
    handlers: BTreeMap<String, Arc<dyn CompensationHandler>>,
    journal: Arc<dyn EventJournal>,
    rollback_order: RollbackOrder,
    failure_mode: CompensationFailureMode,
    retry_policy: CompensationRetryPolicy,
}

impl SagaCoordinator {
    pub fn new(journal: Arc<dyn EventJournal>) -> Self {
        Self {
            handlers: BTreeMap::new(),
            journal,
            rollback_order: RollbackOrder::ReverseCausalLifo,
            failure_mode: CompensationFailureMode::ContinueBestEffort,
            retry_policy: CompensationRetryPolicy::default(),
        }
    }

    pub fn with_rollback_order(mut self, order: RollbackOrder) -> Self {
        self.rollback_order = order;
        self
    }

    pub fn with_failure_mode(mut self, mode: CompensationFailureMode) -> Self {
        self.failure_mode = mode;
        self
    }

    pub fn with_retry_policy(mut self, policy: CompensationRetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    pub fn register_compensation<F, Fut>(
        &mut self,
        compensation_key: impl Into<String>,
        handler: F,
    ) -> &mut Self
    where
        F: Fn(CompensationContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = WorkflowResult<CompensationOutcome>> + Send + 'static,
    {
        self.handlers.insert(
            compensation_key.into(),
            Arc::new(ClosureCompensationHandler::new(handler)),
        );
        self
    }

    pub fn register_handler_object(
        &mut self,
        compensation_key: impl Into<String>,
        handler: Arc<dyn CompensationHandler>,
    ) -> &mut Self {
        self.handlers.insert(compensation_key.into(), handler);
        self
    }

    /// Wraps a forward `RawNodeHandler` so its completion is automatically journaled for compensation.
    pub fn wrap_forward_node<E>(
        &self,
        step_name: impl Into<String>,
        compensation_key: impl Into<String>,
        handler: Arc<dyn RawNodeHandler>,
        extractor: E,
    ) -> Arc<dyn RawNodeHandler>
    where
        E: Fn(&GraphStateView, &NodeExecutionOutput) -> Value + Send + Sync + 'static,
    {
        Arc::new(SagaForwardNode::new(
            step_name,
            compensation_key,
            handler,
            Arc::clone(&self.journal),
            extractor,
        ))
    }

    /// Executes a durable workflow run and automatically triggers Saga rollback compensation
    /// if the workflow terminates with an error, persisting any rollback `StatePatch` onto
    /// the run's durable checkpoint chain!
    pub async fn run_with_saga_protection<S: TypedState>(
        &self,
        runner: &DurableWorkflowRunner<S>,
        thread_id: impl Into<String>,
        initial_state: S,
        config: ExecutionConfig,
    ) -> Result<WorkflowExecutionReport<S>, (WorkflowError, SagaRollbackReport)> {
        let run_id = config.run_id.clone();
        let thread = thread_id.into();
        match runner.start_run(&thread, initial_state, config).await {
            Ok(report) => Ok(report),
            Err(err) => {
                let rollback_report = self
                    .compensate_run(&run_id, &err.to_string())
                    .await
                    .unwrap_or_else(|comp_err| SagaRollbackReport {
                        run_id: run_id.clone(),
                        failure_reason: format!("{err}; rollback journal error: {comp_err}"),
                        status: SagaRollbackStatus::PartiallyCompensated,
                        records: Vec::new(),
                        consolidated_rollback_patch: StatePatch::new(),
                        total_duration_ms: 0,
                    });

                // Apply consolidated rollback state patch onto latest checkpoint if present.
                let _ = self.apply_rollback_patch_to_checkpoint(runner, &run_id, &rollback_report);
                Err((err, rollback_report))
            }
        }
    }

    fn apply_rollback_patch_to_checkpoint<S: TypedState>(
        &self,
        runner: &DurableWorkflowRunner<S>,
        run_id: &RunId,
        report: &SagaRollbackReport,
    ) -> WorkflowResult<()> {
        let Some(latest) = runner.checkpoint_store().latest_for_run(run_id)? else {
            return Ok(());
        };
        let mut ckpt = latest.run_checkpoint.clone();
        ckpt.status = RunStatus::Failed;
        ckpt.frontier.clear();
        if !report.consolidated_rollback_patch.is_empty() {
            let mut reg = runner.graph().plan().channel_prototype.clone();
            reg.import_checkpoint(&ckpt.registry_checkpoint)?;
            let writes = report
                .consolidated_rollback_patch
                .clone()
                .into_channel_writes(&NodeId::start(), ckpt.next_superstep);
            reg.commit_superstep_writes(ckpt.next_superstep, &writes)?;
            ckpt.registry_checkpoint = reg.export_checkpoint();
        }
        let rec = CheckpointRecord::new(&latest.thread_id, Some(latest.checkpoint_id), ckpt)
            .with_tag("saga_compensated");
        runner.checkpoint_store().save(&rec)?;
        Ok(())
    }

    /// Reads completed forward Saga actions for `run_id` from `EventJournal`, filters out
    /// any actions already compensated in an earlier attempt (idempotent crash recovery),
    /// and executes compensating undo handlers according to `RollbackOrder`.
    pub async fn compensate_run(
        &self,
        run_id: &RunId,
        failure_reason: &str,
    ) -> WorkflowResult<SagaRollbackReport> {
        let started = Instant::now();
        let events = self.journal.read_events(run_id, 1)?;

        let mut forward_actions: Vec<PendingForwardAction> = Vec::new();
        let mut already_compensated_steps: BTreeSet<String> = BTreeSet::new();

        for entry in events {
            match entry.payload {
                JournalEventPayload::SagaActionCompleted {
                    step_name,
                    node_id,
                    compensation_key,
                    compensation_context,
                } => {
                    forward_actions.push(PendingForwardAction {
                        sequence: entry.sequence,
                        superstep: entry.superstep,
                        step_name,
                        node_id,
                        compensation_key,
                        payload: compensation_context,
                    });
                }
                JournalEventPayload::SagaCompensationExecuted {
                    step_name,
                    succeeded: true,
                    ..
                } => {
                    already_compensated_steps.insert(step_name);
                }
                _ => {}
            }
        }

        forward_actions.retain(|act| !already_compensated_steps.contains(&act.step_name));

        if forward_actions.is_empty() {
            return Ok(SagaRollbackReport {
                run_id: run_id.clone(),
                failure_reason: failure_reason.to_owned(),
                status: SagaRollbackStatus::NoCompensationsNeeded,
                records: Vec::new(),
                consolidated_rollback_patch: StatePatch::new(),
                total_duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            });
        }

        let mut records = Vec::with_capacity(forward_actions.len());
        let mut consolidated_patch = StatePatch::new();
        let mut all_succeeded = true;

        match self.rollback_order {
            RollbackOrder::ReverseCausalLifo => {
                forward_actions.sort_by(|a, b| b.sequence.cmp(&a.sequence));
                for action in forward_actions {
                    let (rec, patch_opt) = self
                        .execute_one_compensation(run_id, failure_reason, action)
                        .await?;
                    let ok = rec.succeeded;
                    if let Some(patch) = patch_opt {
                        consolidated_patch.merge_from(patch);
                    }
                    records.push(rec);
                    if !ok {
                        all_succeeded = false;
                        if self.failure_mode == CompensationFailureMode::HaltOnFirstFailure {
                            break;
                        }
                    }
                }
            }
            RollbackOrder::ReverseSuperstepWaves => {
                let mut waves: BTreeMap<SuperstepIndex, Vec<PendingForwardAction>> =
                    BTreeMap::new();
                for act in forward_actions {
                    waves.entry(act.superstep).or_default().push(act);
                }

                for (_step, wave_actions) in waves.into_iter().rev() {
                    let mut join_set = JoinSet::new();
                    for action in wave_actions {
                        let coord = self.clone();
                        let rid = run_id.clone();
                        let reason = failure_reason.to_owned();
                        join_set.spawn(async move {
                            coord.execute_one_compensation(&rid, &reason, action).await
                        });
                    }

                    let mut wave_failed = false;
                    while let Some(joined) = join_set.join_next().await {
                        let (rec, patch_opt) = joined.map_err(|e| {
                            WorkflowError::persistence(format!("compensation task panicked: {e}"))
                        })??;
                        if !rec.succeeded {
                            wave_failed = true;
                            all_succeeded = false;
                        }
                        if let Some(patch) = patch_opt {
                            consolidated_patch.merge_from(patch);
                        }
                        records.push(rec);
                    }
                    if wave_failed
                        && self.failure_mode == CompensationFailureMode::HaltOnFirstFailure
                    {
                        break;
                    }
                }
            }
        }

        let status = if all_succeeded {
            SagaRollbackStatus::FullyCompensated
        } else {
            SagaRollbackStatus::PartiallyCompensated
        };

        Ok(SagaRollbackReport {
            run_id: run_id.clone(),
            failure_reason: failure_reason.to_owned(),
            status,
            records,
            consolidated_rollback_patch: consolidated_patch,
            total_duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    async fn execute_one_compensation(
        &self,
        run_id: &RunId,
        failure_reason: &str,
        action: PendingForwardAction,
    ) -> WorkflowResult<(ExecutedCompensationRecord, Option<StatePatch>)> {
        let step_timer = Instant::now();
        let Some(handler) = self.handlers.get(&action.compensation_key) else {
            let detail = format!(
                "missing registered compensation handler for key `{}`",
                action.compensation_key
            );
            self.journal.append(
                run_id,
                action.superstep,
                JournalEventPayload::SagaCompensationExecuted {
                    step_name: action.step_name.clone(),
                    compensation_key: action.compensation_key.clone(),
                    succeeded: false,
                    detail: detail.clone(),
                },
            )?;
            return Ok((
                ExecutedCompensationRecord {
                    step_name: action.step_name,
                    forward_node: action.node_id,
                    forward_superstep: action.superstep,
                    compensation_key: action.compensation_key,
                    attempts_used: 0,
                    succeeded: false,
                    detail,
                    duration_ms: 0,
                },
                None,
            ));
        };

        let max_attempts = self.retry_policy.max_attempts.max(1);
        let mut last_err = String::new();

        for attempt in 1..=max_attempts {
            let ctx = CompensationContext {
                run_id: run_id.clone(),
                step_name: action.step_name.clone(),
                forward_node: action.node_id.clone(),
                forward_superstep: action.superstep,
                compensation_key: action.compensation_key.clone(),
                compensation_payload: action.payload.clone(),
                failure_reason: failure_reason.to_owned(),
                attempt,
            };

            match handler.compensate(ctx).await {
                Ok(outcome) => {
                    let duration_ms =
                        u64::try_from(step_timer.elapsed().as_millis()).unwrap_or(u64::MAX);
                    self.journal.append(
                        run_id,
                        action.superstep,
                        JournalEventPayload::SagaCompensationExecuted {
                            step_name: action.step_name.clone(),
                            compensation_key: action.compensation_key.clone(),
                            succeeded: true,
                            detail: outcome.detail.clone(),
                        },
                    )?;
                    let patch_opt = (!outcome.rollback_patch.is_empty())
                        .then_some(outcome.rollback_patch);
                    return Ok((
                        ExecutedCompensationRecord {
                            step_name: action.step_name,
                            forward_node: action.node_id,
                            forward_superstep: action.superstep,
                            compensation_key: action.compensation_key,
                            attempts_used: attempt,
                            succeeded: true,
                            detail: outcome.detail,
                            duration_ms,
                        },
                        patch_opt,
                    ));
                }
                Err(err) => {
                    last_err = err.to_string();
                    if attempt < max_attempts {
                        tokio::time::sleep(self.retry_policy.delay_for_attempt(attempt)).await;
                    }
                }
            }
        }

        let duration_ms = u64::try_from(step_timer.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.journal.append(
            run_id,
            action.superstep,
            JournalEventPayload::SagaCompensationExecuted {
                step_name: action.step_name.clone(),
                compensation_key: action.compensation_key.clone(),
                succeeded: false,
                detail: last_err.clone(),
            },
        )?;

        Ok((
            ExecutedCompensationRecord {
                step_name: action.step_name,
                forward_node: action.node_id,
                forward_superstep: action.superstep,
                compensation_key: action.compensation_key,
                attempts_used: max_attempts,
                succeeded: false,
                detail: last_err,
                duration_ms,
            },
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::checkpoint_store::InMemoryCheckpointStore;
    use crate::workflow_graph::event_journal::InMemoryEventJournal;
    use crate::workflow_graph::graph::StateGraph;
    use crate::workflow_graph::registry::TypedClosureNode;
    use crate::workflow_graph::types::NodeMetadata;
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct TravelBookingState {
        flight_id: Option<String>,
        hotel_id: Option<String>,
        charged: bool,
    }

    #[tokio::test]
    async fn saga_coordinator_compensates_completed_steps_in_reverse_lifo_order_and_is_idempotent() {
        let journal = Arc::new(InMemoryEventJournal::new());
        let undo_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let mut saga = SagaCoordinator::new(journal.clone());
        let log_flight = undo_log.clone();
        saga.register_compensation("cancel_flight", move |ctx| {
            let log = log_flight.clone();
            async move {
                let fid = ctx.compensation_payload["flight_id"].as_str().unwrap();
                log.lock().unwrap().push(format!("undo_flight:{fid}"));
                let patch = StatePatch::new().set("flight_id", Option::<String>::None)?;
                Ok(CompensationOutcome::ok("flight cancelled").with_rollback_patch(patch))
            }
        });

        let log_hotel = undo_log.clone();
        saga.register_compensation("cancel_hotel", move |ctx| {
            let log = log_hotel.clone();
            async move {
                let hid = ctx.compensation_payload["hotel_id"].as_str().unwrap();
                log.lock().unwrap().push(format!("undo_hotel:{hid}"));
                let patch = StatePatch::new().set("hotel_id", Option::<String>::None)?;
                Ok(CompensationOutcome::ok("hotel cancelled").with_rollback_patch(patch))
            }
        });

        let book_flight = saga.wrap_forward_node(
            "step_book_flight",
            "cancel_flight",
            Arc::new(TypedClosureNode::new(
                |mut st: TravelBookingState, _req| async move {
                    st.flight_id = Some("FL-777".to_owned());
                    Ok(st)
                },
            )),
            |_view, out| json!({"flight_id": out.patch.updates.get(&crate::workflow_graph::types::ChannelKey::new("flight_id").unwrap())}),
        );

        let book_hotel = saga.wrap_forward_node(
            "step_book_hotel",
            "cancel_hotel",
            Arc::new(TypedClosureNode::new(
                |mut st: TravelBookingState, _req| async move {
                    st.hotel_id = Some("HT-888".to_owned());
                    Ok(st)
                },
            )),
            |_view, out| json!({"hotel_id": out.patch.updates.get(&crate::workflow_graph::types::ChannelKey::new("hotel_id").unwrap())}),
        );

        let mut g = StateGraph::<TravelBookingState>::new("travel_saga").unwrap();
        g.add_handler_node("book_flight", NodeMetadata::default(), book_flight)
            .unwrap()
            .add_handler_node("book_hotel", NodeMetadata::default(), book_hotel)
            .unwrap()
            .add_node("charge_card", |_st, req| async move {
                Err(WorkflowError::node_failed(
                    req.node_id.as_str(),
                    req.superstep.as_u64(),
                    false,
                    "card declined",
                ))
            })
            .unwrap()
            .add_entry_edge("book_flight")
            .unwrap()
            .add_edge("book_flight", "book_hotel")
            .unwrap()
            .add_edge("book_hotel", "charge_card")
            .unwrap()
            .add_finish_edge("charge_card")
            .unwrap();

        let runner = DurableWorkflowRunner::new(
            g.compile().unwrap(),
            Arc::new(InMemoryCheckpointStore::new()),
            journal,
        );

        let (_err, rollback) = saga
            .run_with_saga_protection(
                &runner,
                "trip-1",
                TravelBookingState::default(),
                ExecutionConfig::default(),
            )
            .await
            .unwrap_err();

        assert_eq!(rollback.status, SagaRollbackStatus::FullyCompensated);
        assert_eq!(rollback.records.len(), 2);
        // Hotel booked second -> compensated FIRST (strict LIFO)!
        assert_eq!(
            *undo_log.lock().unwrap(),
            vec!["undo_hotel:HT-888", "undo_flight:FL-777"]
        );

        // Re-running compensate_run is 100% idempotent (skips already-compensated steps).
        let second_pass = saga
            .compensate_run(&rollback.run_id, "retry check")
            .await
            .unwrap();
        assert_eq!(second_pass.status, SagaRollbackStatus::NoCompensationsNeeded);
        assert_eq!(undo_log.lock().unwrap().len(), 2);
    }
}
