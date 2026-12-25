use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::workflow_graph::budget::{
    BudgetController, BudgetUsageSnapshot, CancelReason, DEFAULT_MAX_CONCURRENCY, ExecutionBudget,
};
use crate::workflow_graph::error::{
    BudgetError, ErrorClass, ExecutionError, WorkflowError, WorkflowResult,
};
use crate::workflow_graph::graph::CompiledGraphPlan;
use crate::workflow_graph::observer::{ObserverChain, SuperstepObserver};
use crate::workflow_graph::registry::{NodeExecutionOutput, NodeExecutionRequest, RoutingDirective};
use crate::workflow_graph::state_store::{ChannelRegistry, RegistryCheckpoint, StateDiff};
use crate::workflow_graph::types::{
    ChannelKey, ChannelWrite, NodeExecutionMetric, NodeId, RunId, RunStatus, SuperstepIndex,
    SuperstepMetrics, TypedState, WorkflowId, current_epoch_ms,
};

/// Behavior when one of several parallel nodes in a superstep returns an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    /// Immediately cancel sibling tasks in the current superstep and abort the run.
    #[default]
    FailFastCancelSiblings,
    /// Allow sibling tasks in the current superstep to finish and aggregate all node errors.
    CollectAllSuperstepErrors,
}

/// Human-in-the-loop pause descriptor captured when a node returns `RoutingDirective::RequestInterrupt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingInterrupt {
    pub interrupt_id: String,
    pub node_id: NodeId,
    pub superstep: SuperstepIndex,
    pub prompt: String,
    pub payload: Value,
}

/// Complete, self-contained BSP execution cursor capable of deterministic suspension,
/// durable persistence, time-travel branching, and exact superstep resumption.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowRunCheckpoint {
    pub workflow_id: WorkflowId,
    pub run_id: RunId,
    pub next_superstep: SuperstepIndex,
    pub frontier: BTreeSet<NodeId>,
    pub barrier_progress: BTreeMap<String, BTreeSet<NodeId>>,
    pub registry_checkpoint: RegistryCheckpoint,
    pub status: RunStatus,
    pub pending_interrupt: Option<PendingInterrupt>,
}

/// Per-run configuration options supplied to `CompiledGraph::run_with_config`.
#[derive(Debug, Clone)]
pub struct ExecutionConfig {
    pub run_id: RunId,
    pub budget_override: Option<ExecutionBudget>,
    pub max_concurrency: usize,
    pub failure_policy: FailurePolicy,
    pub parent_cancel_token: Option<CancellationToken>,
    pub observers: ObserverChain,
    pub metadata: Arc<BTreeMap<String, Value>>,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            run_id: RunId::generate(),
            budget_override: None,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            failure_policy: FailurePolicy::FailFastCancelSiblings,
            parent_cancel_token: None,
            observers: ObserverChain::new(),
            metadata: Arc::new(BTreeMap::new()),
        }
    }
}

impl ExecutionConfig {
    pub fn with_run_id(mut self, run_id: RunId) -> Self {
        self.run_id = run_id;
        self
    }

    pub fn with_budget(mut self, budget: ExecutionBudget) -> Self {
        self.budget_override = Some(budget);
        self
    }

    pub fn with_max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency.max(1);
        self
    }

    pub fn with_failure_policy(mut self, policy: FailurePolicy) -> Self {
        self.failure_policy = policy;
        self
    }

    pub fn with_cancel_token(mut self, token: CancellationToken) -> Self {
        self.parent_cancel_token = Some(token);
        self
    }

    pub fn with_observer(mut self, observer: Arc<dyn SuperstepObserver>) -> Self {
        self.observers.push(observer);
        self
    }

    pub fn with_metadata_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        Arc::make_mut(&mut self.metadata).insert(key.into(), value);
        self
    }
}

/// Complete report returned when a workflow run converges to `__end__` or pauses at an interrupt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionReport<S> {
    pub workflow_id: WorkflowId,
    pub run_id: RunId,
    pub status: RunStatus,
    pub final_state: S,
    pub raw_channels: BTreeMap<ChannelKey, Value>,
    pub supersteps: Vec<SuperstepMetrics>,
    pub diffs: Vec<StateDiff>,
    pub budget_usage: BudgetUsageSnapshot,
    pub checkpoint: WorkflowRunCheckpoint,
}

/// Output of `CompiledGraph::step_once` for interactive steppers and replay engines.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SingleStepOutcome {
    pub checkpoint: WorkflowRunCheckpoint,
    pub metrics: Option<SuperstepMetrics>,
    pub diff: Option<StateDiff>,
}

struct CompletedNodeTask {
    node_id: NodeId,
    started_at_ms: u64,
    duration_ms: u64,
    result: WorkflowResult<NodeExecutionOutput>,
}

/// Pregel Bulk Synchronous Parallel (BSP) superstep execution engine.
pub struct PregelRuntime;

impl PregelRuntime {
    pub async fn execute_fresh<S: TypedState>(
        plan: &Arc<CompiledGraphPlan>,
        initial_state: S,
        config: ExecutionConfig,
    ) -> WorkflowResult<WorkflowExecutionReport<S>> {
        let mut registry = plan.channel_prototype.clone();
        registry.seed_from_typed_state(&initial_state)?;

        let initial_view = registry.snapshot_view(SuperstepIndex::ZERO);
        let initial_frontier = plan.resolve_initial_frontier(&initial_view).await?;

        let checkpoint = WorkflowRunCheckpoint {
            workflow_id: plan.workflow_id.clone(),
            run_id: config.run_id.clone(),
            next_superstep: SuperstepIndex::ZERO,
            frontier: initial_frontier,
            barrier_progress: BTreeMap::new(),
            registry_checkpoint: registry.export_checkpoint(),
            status: RunStatus::Running,
            pending_interrupt: None,
        };

        Self::execute_from_checkpoint(plan, checkpoint, config).await
    }

    pub async fn execute_from_checkpoint<S: TypedState>(
        plan: &Arc<CompiledGraphPlan>,
        mut checkpoint: WorkflowRunCheckpoint,
        config: ExecutionConfig,
    ) -> WorkflowResult<WorkflowExecutionReport<S>> {
        let mut registry = plan.channel_prototype.clone();
        registry.import_checkpoint(&checkpoint.registry_checkpoint)?;

        let budget = config
            .budget_override
            .clone()
            .unwrap_or_else(|| plan.default_budget.clone());
        let controller = match &config.parent_cancel_token {
            Some(parent) => BudgetController::with_parent_token(budget, parent.child_token()),
            None => BudgetController::new(budget),
        };

        let mut supersteps_log = Vec::new();
        let mut diffs_log = Vec::new();
        let run_id = checkpoint.run_id.clone();

        let start_view = registry.snapshot_view(checkpoint.next_superstep);
        config
            .observers
            .emit_run_started(&plan.workflow_id, &run_id, &start_view)
            .await?;

        checkpoint.status = RunStatus::Running;
        checkpoint.pending_interrupt = None;

        loop {
            if checkpoint.frontier.is_empty() {
                checkpoint.status = RunStatus::Completed;
                break;
            }

            let step_idx = checkpoint.next_superstep;
            if let Err(err) = controller.check_superstep_entry(step_idx) {
                let status = Self::classify_terminal_status(&err);
                let end_view = registry.snapshot_view(step_idx);
                let _ = config
                    .observers
                    .emit_run_finished(
                        &plan.workflow_id,
                        &run_id,
                        status,
                        &end_view,
                        &controller.snapshot(),
                    )
                    .await;
                return Err(err);
            }

            let step_res = Self::run_single_superstep_inner(
                plan,
                &run_id,
                step_idx,
                &checkpoint.frontier,
                &mut checkpoint.barrier_progress,
                &mut registry,
                &controller,
                &config,
            )
            .await;

            match step_res {
                Ok((metrics, diff, next_frontier, maybe_interrupt)) => {
                    controller.record_superstep_completed();
                    supersteps_log.push(metrics);
                    diffs_log.push(diff);
                    checkpoint.next_superstep = step_idx.next();
                    checkpoint.frontier = next_frontier;
                    checkpoint.registry_checkpoint = registry.export_checkpoint();

                    if let Some(interrupt) = maybe_interrupt {
                        checkpoint.status = RunStatus::Interrupted;
                        checkpoint.pending_interrupt = Some(interrupt);
                        break;
                    }
                }
                Err(err) => {
                    let status = Self::classify_terminal_status(&err);
                    let end_view = registry.snapshot_view(step_idx);
                    let _ = config
                        .observers
                        .emit_run_finished(
                            &plan.workflow_id,
                            &run_id,
                            status,
                            &end_view,
                            &controller.snapshot(),
                        )
                        .await;
                    return Err(err);
                }
            }
        }

        checkpoint.registry_checkpoint = registry.export_checkpoint();
        let final_view = registry.snapshot_view(checkpoint.next_superstep);
        let budget_usage = controller.snapshot();

        config
            .observers
            .emit_run_finished(
                &plan.workflow_id,
                &run_id,
                checkpoint.status,
                &final_view,
                &budget_usage,
            )
            .await?;

        let raw_channels = registry.materialize_values();
        let final_state = S::from_channel_map(&raw_channels)?;

        Ok(WorkflowExecutionReport {
            workflow_id: plan.workflow_id.clone(),
            run_id,
            status: checkpoint.status,
            final_state,
            raw_channels,
            supersteps: supersteps_log,
            diffs: diffs_log,
            budget_usage,
            checkpoint,
        })
    }

    pub async fn step_once(
        plan: &Arc<CompiledGraphPlan>,
        mut checkpoint: WorkflowRunCheckpoint,
        config: ExecutionConfig,
    ) -> WorkflowResult<SingleStepOutcome> {
        if checkpoint.frontier.is_empty() {
            checkpoint.status = RunStatus::Completed;
            return Ok(SingleStepOutcome {
                checkpoint,
                metrics: None,
                diff: None,
            });
        }

        let mut registry = plan.channel_prototype.clone();
        registry.import_checkpoint(&checkpoint.registry_checkpoint)?;

        let budget = config
            .budget_override
            .clone()
            .unwrap_or_else(|| plan.default_budget.clone());
        let controller = match &config.parent_cancel_token {
            Some(parent) => BudgetController::with_parent_token(budget, parent.child_token()),
            None => BudgetController::new(budget),
        };

        let step_idx = checkpoint.next_superstep;
        controller.check_superstep_entry(step_idx)?;

        let (metrics, diff, next_frontier, maybe_interrupt) = Self::run_single_superstep_inner(
            plan,
            &checkpoint.run_id,
            step_idx,
            &checkpoint.frontier,
            &mut checkpoint.barrier_progress,
            &mut registry,
            &controller,
            &config,
        )
        .await?;

        controller.record_superstep_completed();
        checkpoint.next_superstep = step_idx.next();
        checkpoint.frontier = next_frontier;
        checkpoint.registry_checkpoint = registry.export_checkpoint();
        if let Some(intr) = maybe_interrupt {
            checkpoint.status = RunStatus::Interrupted;
            checkpoint.pending_interrupt = Some(intr);
        } else if checkpoint.frontier.is_empty() {
            checkpoint.status = RunStatus::Completed;
            checkpoint.pending_interrupt = None;
        } else {
            checkpoint.status = RunStatus::Running;
            checkpoint.pending_interrupt = None;
        }

        Ok(SingleStepOutcome {
            checkpoint,
            metrics: Some(metrics),
            diff: Some(diff),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_single_superstep_inner(
        plan: &Arc<CompiledGraphPlan>,
        run_id: &RunId,
        superstep: SuperstepIndex,
        frontier: &BTreeSet<NodeId>,
        barrier_progress: &mut BTreeMap<String, BTreeSet<NodeId>>,
        registry: &mut ChannelRegistry,
        controller: &BudgetController,
        config: &ExecutionConfig,
    ) -> WorkflowResult<(
        SuperstepMetrics,
        StateDiff,
        BTreeSet<NodeId>,
        Option<PendingInterrupt>,
    )> {
        let step_started = Instant::now();
        let pre_view = registry.snapshot_view(superstep);

        // Sort active nodes by higher metadata priority first, then lexicographic `NodeId`.
        let mut ordered_nodes: Vec<NodeId> = frontier.iter().cloned().collect();
        ordered_nodes.sort_by(|a, b| {
            let pa = plan.nodes.get(a).map_or(0, |n| n.metadata.priority);
            let pb = plan.nodes.get(b).map_or(0, |n| n.metadata.priority);
            pb.cmp(&pa).then_with(|| a.cmp(b))
        });

        config
            .observers
            .emit_superstep_started(run_id, superstep, &ordered_nodes, &pre_view)
            .await?;

        let semaphore = Arc::new(Semaphore::new(config.max_concurrency.max(1)));
        let mut group_locks: BTreeMap<String, Arc<Mutex<()>>> = BTreeMap::new();
        for node_id in &ordered_nodes {
            if let Some(reg_node) = plan.nodes.get(node_id)
                && let Some(group) = &reg_node.metadata.concurrency_group
            {
                group_locks
                    .entry(group.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(())));
            }
        }

        let step_token = controller.child_token();
        let mut join_set = JoinSet::new();

        for node_id in &ordered_nodes {
            let reg_node = plan.nodes.get(node_id).ok_or_else(|| {
                WorkflowError::execution(ExecutionError::InternalInvariant {
                    invariant: format!("frontier node `{node_id}` missing from compiled plan"),
                })
            })?;

            controller.reserve_node_execution(&reg_node.metadata)?;
            config
                .observers
                .emit_node_started(run_id, superstep, node_id, 1)
                .await?;

            let sem_clone = Arc::clone(&semaphore);
            let group_lock = reg_node
                .metadata
                .concurrency_group
                .as_ref()
                .and_then(|g| group_locks.get(g).cloned());

            let node_token = step_token.child_token();
            let timeout_opt = controller.effective_node_timeout(node_id, step_started);
            let req = NodeExecutionRequest {
                workflow_id: plan.workflow_id.clone(),
                run_id: run_id.clone(),
                node_id: node_id.clone(),
                superstep,
                attempt: 1,
                state_view: pre_view.clone(),
                cancel_token: node_token.clone(),
                effective_timeout: timeout_opt,
                metadata: Arc::clone(&config.metadata),
            };
            let handler = Arc::clone(&reg_node.handler);
            let task_node_id = node_id.clone();

            join_set.spawn(async move {
                let _permit = sem_clone.acquire_owned().await;
                let _group_guard = match &group_lock {
                    Some(m) => Some(m.lock().await),
                    None => None,
                };

                let started_ms = current_epoch_ms();
                let node_timer = Instant::now();

                let result = match timeout_opt {
                    Some(limit) => tokio::select! {
                        biased;
                        () = node_token.cancelled() => {
                            Err(BudgetError::Cancelled {
                                reason: format!("node `{task_node_id}` cancelled during superstep {superstep}"),
                            }.into())
                        }
                        timed = tokio::time::timeout(limit, handler.execute(req)) => {
                            match timed {
                                Ok(res) => res,
                                Err(_) => Err(BudgetError::node_timeout(
                                    task_node_id.as_str(),
                                    superstep.as_u64(),
                                    limit,
                                ).into()),
                            }
                        }
                    },
                    None => tokio::select! {
                        biased;
                        () = node_token.cancelled() => {
                            Err(BudgetError::Cancelled {
                                reason: format!("node `{task_node_id}` cancelled during superstep {superstep}"),
                            }.into())
                        }
                        res = handler.execute(req) => res,
                    },
                };

                let duration_ms =
                    u64::try_from(node_timer.elapsed().as_millis()).unwrap_or(u64::MAX);
                CompletedNodeTask {
                    node_id: task_node_id,
                    started_at_ms: started_ms,
                    duration_ms,
                    result,
                }
            });
        }

        let mut completed_outputs: BTreeMap<NodeId, NodeExecutionOutput> = BTreeMap::new();
        let mut node_metrics_map: BTreeMap<NodeId, NodeExecutionMetric> = BTreeMap::new();
        let mut collected_errors: Vec<WorkflowError> = Vec::new();

        while let Some(joined) = join_set.join_next().await {
            let task_out = match joined {
                Ok(done) => done,
                Err(join_err) => {
                    let err = WorkflowError::execution(ExecutionError::NodeTaskJoinError {
                        node_id: "<unknown>".to_owned(),
                        details: join_err.to_string(),
                    });
                    step_token.cancel();
                    join_set.abort_all();
                    return Err(err);
                }
            };

            match task_out.result {
                Ok(output) => {
                    if let Err(budget_err) = controller.consume_tokens(output.tokens_consumed) {
                        step_token.cancel();
                        join_set.abort_all();
                        return Err(budget_err);
                    }
                    if let Err(budget_err) =
                        controller.consume_cost_micros(output.cost_micros_consumed)
                    {
                        step_token.cancel();
                        join_set.abort_all();
                        return Err(budget_err);
                    }

                    let metric = NodeExecutionMetric {
                        node_id: task_out.node_id.clone(),
                        superstep,
                        started_at_ms: task_out.started_at_ms,
                        duration_ms: task_out.duration_ms,
                        channels_written: output.patch.updates.keys().cloned().collect(),
                        tokens_consumed: output.tokens_consumed,
                        cost_micros_consumed: output.cost_micros_consumed,
                        succeeded: true,
                        error_message: None,
                    };
                    config.observers.emit_node_completed(run_id, &metric).await?;
                    node_metrics_map.insert(task_out.node_id.clone(), metric);
                    completed_outputs.insert(task_out.node_id, output);
                }
                Err(err) => {
                    let metric = NodeExecutionMetric {
                        node_id: task_out.node_id.clone(),
                        superstep,
                        started_at_ms: task_out.started_at_ms,
                        duration_ms: task_out.duration_ms,
                        channels_written: Vec::new(),
                        tokens_consumed: 0,
                        cost_micros_consumed: 0,
                        succeeded: false,
                        error_message: Some(err.to_string()),
                    };
                    let _ = config.observers.emit_node_completed(run_id, &metric).await;
                    node_metrics_map.insert(task_out.node_id.clone(), metric);

                    if config.failure_policy == FailurePolicy::FailFastCancelSiblings {
                        controller.cancel(CancelReason::SiblingNodeFailed {
                            failed_node: task_out.node_id.as_str().to_owned(),
                            superstep: superstep.as_u64(),
                        });
                        step_token.cancel();
                        join_set.abort_all();
                        return Err(err);
                    }
                    collected_errors.push(err);
                }
            }
        }

        if !collected_errors.is_empty() {
            if collected_errors.len() == 1 {
                return Err(collected_errors.remove(0));
            }
            let summaries: Vec<String> = collected_errors.iter().map(ToString::to_string).collect();
            return Err(ExecutionError::AggregateSuperstepFailure {
                superstep: superstep.as_u64(),
                count: summaries.len(),
                summaries,
            }
            .into());
        }

        // Check superstep wall-clock timeout before committing state.
        if let Some(step_limit) = controller.budget().superstep_timeout {
            let step_elapsed = step_started.elapsed();
            if step_elapsed > step_limit {
                let elapsed_ms = u64::try_from(step_elapsed.as_millis()).unwrap_or(u64::MAX);
                let limit_ms = u64::try_from(step_limit.as_millis()).unwrap_or(u64::MAX);
                controller.cancel(CancelReason::SuperstepTimeout {
                    superstep: superstep.as_u64(),
                    limit_ms,
                });
                return Err(BudgetError::SuperstepTimeout {
                    superstep: superstep.as_u64(),
                    elapsed_ms,
                    limit_ms,
                }
                .into());
            }
        }

        // Phase 3: Combine writes deterministically in `NodeId` order & commit atomically.
        let mut all_writes: Vec<ChannelWrite> = Vec::new();
        let mut directives: BTreeMap<NodeId, RoutingDirective> = BTreeMap::new();
        for (node_id, output) in completed_outputs {
            let writes = output.patch.into_channel_writes(&node_id, superstep);
            all_writes.extend(writes);
            directives.insert(node_id, output.directive);
        }

        let writes_count = all_writes.len();
        let diff = registry.commit_superstep_writes(superstep, &all_writes)?;
        let post_view = registry.snapshot_view(superstep.next());

        // Phase 4: Evaluate routing directives, static edges, conditional routers, and barrier joins.
        let mut next_frontier = BTreeSet::new();
        let mut terminate_requested = false;
        let mut pending_interrupt: Option<PendingInterrupt> = None;

        for (node_id, directive) in directives {
            match directive {
                RoutingDirective::TerminateRun => {
                    terminate_requested = true;
                }
                RoutingDirective::JumpTo(targets) => {
                    for target in targets {
                        if target.is_end() {
                            continue;
                        }
                        if !plan.nodes.contains_key(&target) {
                            return Err(ExecutionError::UnknownDynamicTarget {
                                source_node: node_id.as_str().to_owned(),
                                target_node: target.as_str().to_owned(),
                            }
                            .into());
                        }
                        next_frontier.insert(target);
                    }
                }
                RoutingDirective::RequestInterrupt {
                    interrupt_id,
                    prompt,
                    payload,
                } => {
                    // Still compute the normal outgoing frontier for `node_id` so resuming
                    // from the checkpoint continues seamlessly at the downstream successors!
                    Self::collect_standard_successors(
                        plan,
                        &node_id,
                        &post_view,
                        barrier_progress,
                        &mut next_frontier,
                    )
                    .await?;
                    if pending_interrupt.is_none() {
                        pending_interrupt = Some(PendingInterrupt {
                            interrupt_id,
                            node_id,
                            superstep,
                            prompt,
                            payload,
                        });
                    }
                }
                RoutingDirective::FollowGraphEdges => {
                    Self::collect_standard_successors(
                        plan,
                        &node_id,
                        &post_view,
                        barrier_progress,
                        &mut next_frontier,
                    )
                    .await?;
                }
            }
        }

        if terminate_requested {
            next_frontier.clear();
        }

        let step_duration_ms =
            u64::try_from(step_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let metrics = SuperstepMetrics {
            superstep,
            active_nodes: ordered_nodes,
            next_frontier: next_frontier.iter().cloned().collect(),
            duration_ms: step_duration_ms,
            writes_committed: writes_count,
            state_version: post_view.version(),
            state_fingerprint: post_view.fingerprint().clone(),
            node_metrics: node_metrics_map.into_values().collect(),
        };

        config
            .observers
            .emit_superstep_committed(run_id, &metrics, &diff, &post_view)
            .await?;

        Ok((metrics, diff, next_frontier, pending_interrupt))
    }

    async fn collect_standard_successors(
        plan: &CompiledGraphPlan,
        source: &NodeId,
        post_view: &crate::workflow_graph::state_store::GraphStateView,
        barrier_progress: &mut BTreeMap<String, BTreeSet<NodeId>>,
        next_frontier: &mut BTreeSet<NodeId>,
    ) -> WorkflowResult<()> {
        if let Some(edges) = plan.static_out_edges.get(source) {
            for edge in edges {
                if !edge.to.is_end() {
                    next_frontier.insert(edge.to.clone());
                }
            }
        }

        if let Some(groups) = plan.conditional_out_edges.get(source) {
            for group in groups {
                let targets = group.resolve_targets(post_view).await?;
                for target in targets {
                    if !target.is_end() {
                        next_frontier.insert(target);
                    }
                }
            }
        }

        for barrier in &plan.barrier_edges {
            if barrier.sources.contains(source) {
                let arrived = barrier_progress
                    .entry(barrier.barrier_id.clone())
                    .or_default();
                arrived.insert(source.clone());
                if barrier.sources.iter().all(|s| arrived.contains(s)) {
                    arrived.clear();
                    if !barrier.target.is_end() {
                        next_frontier.insert(barrier.target.clone());
                    }
                }
            }
        }

        Ok(())
    }

    fn classify_terminal_status(err: &WorkflowError) -> RunStatus {
        match err.class() {
            ErrorClass::Cancelled => RunStatus::Cancelled,
            ErrorClass::TimedOut => RunStatus::TimedOut,
            ErrorClass::Interrupted => RunStatus::Interrupted,
            _ => RunStatus::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::channels::{ListDedupPolicy, MapMergePolicy};
    use crate::workflow_graph::graph::StateGraph;
    use crate::workflow_graph::observer::InMemoryTraceObserver;
    use crate::workflow_graph::types::{NodeMetadata, StatePatch};
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::time::Duration;

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct ResearchState {
        query: String,
        iteration: u32,
        notes: Vec<String>,
        scores: BTreeMap<String, i64>,
        final_answer: Option<String>,
    }

    #[tokio::test]
    async fn pregel_diamond_fanout_barrier_and_reducers_converge_deterministically() {
        let mut builder = StateGraph::<ResearchState>::new("diamond_research").unwrap();
        builder
            .add_append_list_channel("notes", ListDedupPolicy::None, None)
            .unwrap()
            .add_merge_map_channel("scores", MapMergePolicy::NumericAccumulate)
            .unwrap()
            .add_ephemeral_barrier_channel("sync_payload", ["branch_a", "branch_b"])
            .unwrap();

        builder
            .add_node("seed", |mut st, _req| async move {
                st.notes.push(format!("seed:{}", st.query));
                Ok(st)
            })
            .unwrap();

        builder
            .add_raw_node("branch_a", NodeMetadata::default(), |_req| async move {
                let patch = StatePatch::new()
                    .set("notes", vec!["from_a"])?
                    .set("scores", json!({"relevance": 4, "depth": 2}))?
                    .set("sync_payload", json!("ready_a"))?;
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(120))
            })
            .unwrap();

        builder
            .add_raw_node("branch_b", NodeMetadata::default(), |_req| async move {
                let patch = StatePatch::new()
                    .set("notes", vec!["from_b"])?
                    .set("scores", json!({"relevance": 6, "novelty": 5}))?
                    .set("sync_payload", json!("ready_b"))?;
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(180))
            })
            .unwrap();

        builder
            .add_raw_node("synthesize", NodeMetadata::default(), |req| async move {
                let barrier_val = req.state_view.get_raw("sync_payload").cloned().unwrap();
                assert_eq!(
                    barrier_val,
                    json!({"branch_a": "ready_a", "branch_b": "ready_b"})
                );
                let notes: Vec<String> = req.state_view.get_typed("notes")?;
                let patch =
                    StatePatch::new().set("final_answer", Some(notes.join("|")))?;
                Ok(NodeExecutionOutput::from_patch(patch))
            })
            .unwrap();

        builder
            .add_entry_edge("seed")
            .unwrap()
            .add_edge("seed", "branch_a")
            .unwrap()
            .add_edge("seed", "branch_b")
            .unwrap()
            .add_barrier_edge(["branch_a", "branch_b"], "synthesize")
            .unwrap()
            .add_finish_edge("synthesize")
            .unwrap();

        let graph = builder.compile().unwrap();
        assert!(graph.topology().is_acyclic);

        let trace = Arc::new(InMemoryTraceObserver::new());
        let cfg = ExecutionConfig::default().with_observer(trace.clone());

        let report = graph
            .run_with_config(
                ResearchState {
                    query: "rust-bsp".to_owned(),
                    ..Default::default()
                },
                cfg,
            )
            .await
            .unwrap();

        assert_eq!(report.status, RunStatus::Completed);
        assert_eq!(report.supersteps.len(), 3);
        assert_eq!(
            report.final_state.final_answer.as_deref(),
            Some("seed:rust-bsp|from_a|from_b")
        );
        assert_eq!(report.final_state.scores.get("relevance"), Some(&10));
        assert_eq!(report.budget_usage.tokens_consumed, 300);
        // EphemeralBarrierChannel auto-clears after `synthesize` superstep finishes!
        assert!(!report.raw_channels.contains_key(&ChannelKey::new("sync_payload").unwrap()));
        assert!(!trace.snapshot_events().is_empty());
    }

    #[tokio::test]
    async fn pregel_cyclic_loop_interrupt_and_checkpoint_resume() {
        let mut builder = StateGraph::<ResearchState>::new("cyclic_agent").unwrap();

        builder
            .add_directive_node("think", NodeMetadata::default(), |mut st, _req| async move {
                st.iteration += 1;
                st.notes.push(format!("step_{}", st.iteration));
                if st.iteration == 2 {
                    return Ok((
                        st,
                        RoutingDirective::RequestInterrupt {
                            interrupt_id: "gate_2".to_owned(),
                            prompt: "Approve iteration 2?".to_owned(),
                            payload: json!({"iter": 2}),
                        },
                    ));
                }
                Ok((st, RoutingDirective::FollowGraphEdges))
            })
            .unwrap();

        builder
            .add_node("act", |mut st, _req| async move {
                if st.iteration >= 3 {
                    st.final_answer = Some("converged".to_owned());
                }
                Ok(st)
            })
            .unwrap();

        builder
            .add_entry_edge("think")
            .unwrap()
            .add_edge("think", "act")
            .unwrap()
            .add_conditional_edges(
                "act",
                |st: &ResearchState| {
                    if st.final_answer.is_some() {
                        Ok("done")
                    } else {
                        Ok("loop")
                    }
                },
                [("loop", "think"), ("done", "__end__")],
            )
            .unwrap();

        let graph = builder.compile().unwrap();
        let paused = graph.run(ResearchState::default()).await.unwrap();
        assert_eq!(paused.status, RunStatus::Interrupted);
        assert_eq!(paused.final_state.iteration, 2);
        assert_eq!(
            paused
                .checkpoint
                .pending_interrupt
                .as_ref()
                .map(|i| i.interrupt_id.as_str()),
            Some("gate_2")
        );

        // Resume directly from the serialized checkpoint!
        let ckpt_json = serde_json::to_string(&paused.checkpoint).unwrap();
        let restored_ckpt: WorkflowRunCheckpoint = serde_json::from_str(&ckpt_json).unwrap();
        let finished = graph
            .resume_from_checkpoint(restored_ckpt, ExecutionConfig::default())
            .await
            .unwrap();
        assert_eq!(finished.status, RunStatus::Completed);
        assert_eq!(finished.final_state.iteration, 3);
        assert_eq!(finished.final_state.final_answer.as_deref(), Some("converged"));
    }

    #[tokio::test]
    async fn pregel_enforces_per_node_timeout_and_cancels_cleanly() {
        let mut builder = StateGraph::<ResearchState>::new("timeout_graph")
            .unwrap()
            .with_default_budget(
                ExecutionBudget::default().with_default_node_timeout(Duration::from_millis(40)),
            );

        builder
            .add_node("slow_worker", |st, _req| async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                Ok(st)
            })
            .unwrap()
            .add_entry_edge("slow_worker")
            .unwrap()
            .add_finish_edge("slow_worker")
            .unwrap();

        let graph = builder.compile().unwrap();
        let err = graph.run(ResearchState::default()).await.unwrap_err();
        assert_eq!(err.class(), ErrorClass::TimedOut);
    }
}
