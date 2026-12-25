use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workflow_graph::checkpoint_store::{
    CheckpointFilter, CheckpointId, CheckpointRecord, CheckpointStore,
};
use crate::workflow_graph::durable_runner::DurableWorkflowRunner;
use crate::workflow_graph::error::{WorkflowError, WorkflowResult};
use crate::workflow_graph::event_journal::{EventJournal, JournalEventPayload};
use crate::workflow_graph::graph::CompiledGraph;
use crate::workflow_graph::pregel::{ExecutionConfig, WorkflowExecutionReport, WorkflowRunCheckpoint};
use crate::workflow_graph::types::{
    ChannelKey, NodeId, RunId, RunStatus, StateFingerprint, StatePatch, SuperstepIndex, TypedState,
};

/// Declarative specification for creating a counterfactual time-travel branch from a checkpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StateForkRequest {
    /// Optional explicit `RunId` for the newly forked branch; generated if `None`.
    pub new_run_id: Option<RunId>,
    /// Optional target `thread_id`; inherits source checkpoint's thread if `None`.
    pub target_thread_id: Option<String>,
    /// Counterfactual channel updates injected into the historical state prior to resuming.
    pub state_patch: StatePatch,
    /// Optional explicit active node frontier override replacing the recorded `frontier`.
    pub frontier_override: Option<BTreeSet<NodeId>>,
    /// Human-readable audit note persisted as a checkpoint tag/metadata entry.
    pub fork_reason: Option<String>,
}

impl StateForkRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_patch(mut self, patch: StatePatch) -> Self {
        self.state_patch = patch;
        self
    }

    pub fn with_frontier_override<I>(mut self, nodes: I) -> Self
    where
        I: IntoIterator<Item = NodeId>,
    {
        self.frontier_override = Some(nodes.into_iter().collect());
        self
    }

    pub fn with_target_thread(mut self, thread_id: impl Into<String>) -> Self {
        self.target_thread_id = Some(thread_id.into());
        self
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.fork_reason = Some(reason.into());
        self
    }
}

/// Created time-travel branch handle pointing to its newly persisted root checkpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForkedTimelineHandle {
    pub source_checkpoint_id: CheckpointId,
    pub source_run_id: RunId,
    pub source_superstep: SuperstepIndex,
    pub forked_checkpoint_id: CheckpointId,
    pub forked_run_id: RunId,
    pub thread_id: String,
    pub initial_fingerprint: StateFingerprint,
    pub active_frontier: BTreeSet<NodeId>,
}

/// First point of state or control-flow divergence detected during deterministic journal replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayDivergence {
    pub superstep: SuperstepIndex,
    pub expected_fingerprint: StateFingerprint,
    pub actual_fingerprint: StateFingerprint,
    pub expected_next_frontier: Vec<NodeId>,
    pub actual_next_frontier: Vec<NodeId>,
    pub mismatched_channels: Vec<ChannelDivergence>,
}

/// Channel-level JSON value discrepancy observed during replay or branch comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelDivergence {
    pub channel: ChannelKey,
    pub left_value: Option<Value>,
    pub right_value: Option<Value>,
}

/// Audit report produced by `TimeTravelEngine::replay_and_verify_run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeterministicReplayReport {
    pub original_run_id: RunId,
    pub replay_run_id: RunId,
    pub supersteps_replayed: u64,
    pub deterministic_match: bool,
    pub first_divergence: Option<ReplayDivergence>,
    pub final_fingerprint: StateFingerprint,
}

/// Side-by-side comparison between two workflow runs (e.g., baseline vs counterfactual fork).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineComparisonReport {
    pub left_run_id: RunId,
    pub right_run_id: RunId,
    pub common_ancestor_checkpoint: Option<CheckpointId>,
    pub left_supersteps: u64,
    pub right_supersteps: u64,
    pub left_status: RunStatus,
    pub right_status: RunStatus,
    pub channel_differences: Vec<ChannelDivergence>,
}

/// Time-travel state branching, thread rewinding, and deterministic replay engine.
pub struct TimeTravelEngine<S: TypedState = Value> {
    graph: CompiledGraph<S>,
    checkpoints: Arc<dyn CheckpointStore>,
    journal: Arc<dyn EventJournal>,
    _marker: PhantomData<fn() -> S>,
}

impl<S: TypedState> TimeTravelEngine<S> {
    pub fn new(
        graph: CompiledGraph<S>,
        checkpoints: Arc<dyn CheckpointStore>,
        journal: Arc<dyn EventJournal>,
    ) -> Self {
        Self {
            graph,
            checkpoints,
            journal,
            _marker: PhantomData,
        }
    }

    pub fn from_durable_runner(runner: &DurableWorkflowRunner<S>) -> Self {
        Self::new(
            runner.graph().clone(),
            Arc::clone(runner.checkpoint_store()),
            Arc::clone(runner.event_journal()),
        )
    }

    /// Forks execution history from `source_checkpoint_id`, applies any counterfactual
    /// `StatePatch` and `frontier_override`, persists the new branch's genesis checkpoint
    /// (linked via `parent_checkpoint_id = Some(source_checkpoint_id)`), and appends a
    /// `RunInitialized` event to the new branch's `EventJournal`.
    pub fn fork_from_checkpoint(
        &self,
        source_checkpoint_id: &CheckpointId,
        request: StateForkRequest,
    ) -> WorkflowResult<ForkedTimelineHandle> {
        let source_rec = self
            .checkpoints
            .get(source_checkpoint_id)?
            .ok_or_else(|| {
                WorkflowError::persistence(format!(
                    "cannot fork: source checkpoint `{source_checkpoint_id}` does not exist"
                ))
            })?;
        source_rec.verify_integrity()?;

        if let Some(override_nodes) = &request.frontier_override {
            for node in override_nodes {
                if !node.is_end() && !self.graph.plan().nodes.contains_key(node) {
                    return Err(WorkflowError::persistence(format!(
                        "fork frontier override references unknown node `{node}`"
                    )));
                }
            }
        }

        let mut registry = self.graph.plan().channel_prototype.clone();
        registry.import_checkpoint(&source_rec.run_checkpoint.registry_checkpoint)?;

        if !request.state_patch.is_empty() {
            let writes = request
                .state_patch
                .into_channel_writes(&NodeId::start(), source_rec.superstep);
            registry.commit_superstep_writes(source_rec.superstep, &writes)?;
        }

        let forked_run_id = match request.new_run_id {
            Some(id) => id,
            None => RunId::generate(),
        };
        let target_thread = request
            .target_thread_id
            .unwrap_or_else(|| source_rec.thread_id.clone());

        let active_frontier = match request.frontier_override {
            Some(override_set) => override_set
                .into_iter()
                .filter(|n| !n.is_end())
                .collect(),
            None => source_rec.run_checkpoint.frontier.clone(),
        };

        let status = if active_frontier.is_empty() {
            RunStatus::Completed
        } else {
            RunStatus::Pending
        };

        let new_reg_ckpt = registry.export_checkpoint();
        let initial_fingerprint = new_reg_ckpt.fingerprint.clone();

        let forked_run_ckpt = WorkflowRunCheckpoint {
            workflow_id: self.graph.workflow_id().clone(),
            run_id: forked_run_id.clone(),
            next_superstep: source_rec.superstep,
            frontier: active_frontier.clone(),
            barrier_progress: source_rec.run_checkpoint.barrier_progress.clone(),
            registry_checkpoint: new_reg_ckpt,
            status,
            pending_interrupt: None,
        };

        let mut record = CheckpointRecord::new(
            &target_thread,
            Some(source_rec.checkpoint_id.clone()),
            forked_run_ckpt,
        )
        .with_tag("time_travel_fork");
        if let Some(reason) = &request.fork_reason {
            record = record.with_tag(format!("fork_reason:{reason}"));
        }

        let forked_ckpt_id = record.checkpoint_id.clone();
        self.checkpoints.save(&record)?;

        self.journal.append(
            &forked_run_id,
            source_rec.superstep,
            JournalEventPayload::RunInitialized {
                workflow_id: self.graph.workflow_id().clone(),
                initial_channels: registry.materialize_values(),
                initial_fingerprint: initial_fingerprint.clone(),
            },
        )?;

        Ok(ForkedTimelineHandle {
            source_checkpoint_id: source_rec.checkpoint_id,
            source_run_id: source_rec.run_id,
            source_superstep: source_rec.superstep,
            forked_checkpoint_id: forked_ckpt_id,
            forked_run_id,
            thread_id: target_thread,
            initial_fingerprint,
            active_frontier,
        })
    }

    /// Forks a historical run at a specific superstep boundary `(source_run_id, superstep)`.
    pub fn fork_at_superstep(
        &self,
        source_run_id: &RunId,
        superstep: SuperstepIndex,
        request: StateForkRequest,
    ) -> WorkflowResult<ForkedTimelineHandle> {
        let rec = self
            .checkpoints
            .get_at_superstep(source_run_id, superstep)?
            .ok_or_else(|| {
                WorkflowError::persistence(format!(
                    "no checkpoint found for run `{source_run_id}` at superstep {superstep}"
                ))
            })?;
        self.fork_from_checkpoint(&rec.checkpoint_id, request)
    }

    /// Forks from `source_checkpoint_id` and immediately runs the counterfactual branch to completion.
    pub async fn fork_and_execute(
        &self,
        source_checkpoint_id: &CheckpointId,
        request: StateForkRequest,
        config: ExecutionConfig,
    ) -> WorkflowResult<(ForkedTimelineHandle, WorkflowExecutionReport<S>)> {
        let handle = self.fork_from_checkpoint(source_checkpoint_id, request)?;
        let runner = DurableWorkflowRunner::new(
            self.graph.clone(),
            Arc::clone(&self.checkpoints),
            Arc::clone(&self.journal),
        );
        let report = runner.recover_run(&handle.forked_run_id, config).await?;
        Ok((handle, report))
    }

    /// Re-executes `original_run_id` step-by-step from its superstep-0 genesis checkpoint
    /// and verifies that every superstep produces bit-for-bit identical `StateFingerprint`s
    /// and `next_frontier` transitions compared against the recorded `EventJournal`.
    pub async fn replay_and_verify_run(
        &self,
        original_run_id: &RunId,
        mut config: ExecutionConfig,
    ) -> WorkflowResult<DeterministicReplayReport> {
        let genesis = self
            .checkpoints
            .get_at_superstep(original_run_id, SuperstepIndex::ZERO)?
            .ok_or_else(|| {
                WorkflowError::persistence(format!(
                    "cannot replay `{original_run_id}`: missing superstep-0 genesis checkpoint"
                ))
            })?;
        genesis.verify_integrity()?;

        // Extract expected post-superstep fingerprints & frontiers from original journal.
        let events = self.journal.read_events(original_run_id, 1)?;
        let mut expected_steps: BTreeMap<SuperstepIndex, (StateFingerprint, Vec<NodeId>)> =
            BTreeMap::new();
        for entry in &events {
            if let JournalEventPayload::SuperstepCommitted {
                diff,
                next_frontier,
            } = &entry.payload
            {
                expected_steps.insert(
                    entry.superstep,
                    (diff.new_fingerprint.clone(), next_frontier.clone()),
                );
            }
        }

        let replay_run_id = RunId::generate();
        config = config.with_run_id(replay_run_id.clone());

        let mut cursor = genesis.run_checkpoint.clone();
        cursor.run_id = replay_run_id.clone();

        let mut supersteps_replayed = 0u64;
        let mut first_divergence: Option<ReplayDivergence> = None;

        while !cursor.frontier.is_empty() {
            let step_being_run = cursor.next_superstep;
            let outcome = self.graph.step_once(cursor, config.clone()).await?;
            cursor = outcome.checkpoint;
            supersteps_replayed += 1;

            if first_divergence.is_none()
                && let Some((exp_fp, exp_frontier)) = expected_steps.get(&step_being_run)
            {
                let actual_fp = cursor.registry_checkpoint.fingerprint.clone();
                let actual_frontier: Vec<NodeId> = cursor.frontier.iter().cloned().collect();
                if &actual_fp != exp_fp || actual_frontier != *exp_frontier {
                    let mismatched_channels = self.diff_checkpoint_vs_historical(
                        original_run_id,
                        step_being_run.next(),
                        &cursor,
                    )?;
                    first_divergence = Some(ReplayDivergence {
                        superstep: step_being_run,
                        expected_fingerprint: exp_fp.clone(),
                        actual_fingerprint: actual_fp,
                        expected_next_frontier: exp_frontier.clone(),
                        actual_next_frontier: actual_frontier,
                        mismatched_channels,
                    });
                }
            }

            if cursor.status == RunStatus::Interrupted {
                break;
            }
        }

        Ok(DeterministicReplayReport {
            original_run_id: original_run_id.clone(),
            replay_run_id,
            supersteps_replayed,
            deterministic_match: first_divergence.is_none(),
            first_divergence,
            final_fingerprint: cursor.registry_checkpoint.fingerprint,
        })
    }

    /// Compares the latest checkpoints of two timeline runs, finding their lowest common
    /// ancestor checkpoint (if forked) and computing channel-level JSON differences.
    pub fn compare_timelines(
        &self,
        left_run_id: &RunId,
        right_run_id: &RunId,
    ) -> WorkflowResult<TimelineComparisonReport> {
        let left = self.checkpoints.latest_for_run(left_run_id)?.ok_or_else(|| {
            WorkflowError::persistence(format!("left run `{left_run_id}` not found"))
        })?;
        let right = self
            .checkpoints
            .latest_for_run(right_run_id)?
            .ok_or_else(|| {
                WorkflowError::persistence(format!("right run `{right_run_id}` not found"))
            })?;

        let left_lineage = self.checkpoints.lineage(&left.checkpoint_id)?;
        let right_lineage = self.checkpoints.lineage(&right.checkpoint_id)?;
        let right_ids: BTreeSet<CheckpointId> = right_lineage
            .iter()
            .map(|r| r.checkpoint_id.clone())
            .collect();
        let common_ancestor_checkpoint = left_lineage
            .iter()
            .rev()
            .find(|r| right_ids.contains(&r.checkpoint_id))
            .map(|r| r.checkpoint_id.clone());

        let left_vals = Self::extract_envelope_values(&left.run_checkpoint);
        let right_vals = Self::extract_envelope_values(&right.run_checkpoint);
        let channel_differences = Self::compute_value_divergences(&left_vals, &right_vals);

        let left_all = self.checkpoints.list(&CheckpointFilter {
            run_id: Some(left_run_id.clone()),
            ..Default::default()
        })?;
        let right_all = self.checkpoints.list(&CheckpointFilter {
            run_id: Some(right_run_id.clone()),
            ..Default::default()
        })?;

        Ok(TimelineComparisonReport {
            left_run_id: left_run_id.clone(),
            right_run_id: right_run_id.clone(),
            common_ancestor_checkpoint,
            left_supersteps: left_all
                .iter()
                .map(|c| c.superstep.as_u64())
                .max()
                .unwrap_or(0),
            right_supersteps: right_all
                .iter()
                .map(|c| c.superstep.as_u64())
                .max()
                .unwrap_or(0),
            left_status: left.status,
            right_status: right.status,
            channel_differences,
        })
    }

    fn diff_checkpoint_vs_historical(
        &self,
        original_run_id: &RunId,
        target_superstep: SuperstepIndex,
        replay_ckpt: &WorkflowRunCheckpoint,
    ) -> WorkflowResult<Vec<ChannelDivergence>> {
        let Some(hist_rec) = self
            .checkpoints
            .get_at_superstep(original_run_id, target_superstep)?
        else {
            return Ok(Vec::new());
        };
        let hist_vals = Self::extract_envelope_values(&hist_rec.run_checkpoint);
        let replay_vals = Self::extract_envelope_values(replay_ckpt);
        Ok(Self::compute_value_divergences(&hist_vals, &replay_vals))
    }

    fn extract_envelope_values(ckpt: &WorkflowRunCheckpoint) -> BTreeMap<ChannelKey, Value> {
        let mut map = BTreeMap::new();
        for (k, env) in &ckpt.registry_checkpoint.envelopes {
            if let Some(v) = &env.value {
                map.insert(k.clone(), v.clone());
            }
        }
        map
    }

    fn compute_value_divergences(
        left: &BTreeMap<ChannelKey, Value>,
        right: &BTreeMap<ChannelKey, Value>,
    ) -> Vec<ChannelDivergence> {
        let all_keys: BTreeSet<ChannelKey> = left.keys().chain(right.keys()).cloned().collect();
        let mut out = Vec::new();
        for key in all_keys {
            let l = left.get(&key).cloned();
            let r = right.get(&key).cloned();
            if l != r {
                out.push(ChannelDivergence {
                    channel: key,
                    left_value: l,
                    right_value: r,
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::graph::StateGraph;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct SimState {
        multiplier: i64,
        value: i64,
    }

    #[tokio::test]
    async fn time_travel_forks_counterfactual_branch_and_verifies_deterministic_replay() {
        let mut g = StateGraph::<SimState>::new("time_travel_sim").unwrap();
        g.add_node("step_one", |mut s, _req| async move {
            s.value += 10;
            Ok(s)
        })
        .unwrap()
        .add_node("step_two", |mut s, _req| async move {
            s.value *= s.multiplier;
            Ok(s)
        })
        .unwrap()
        .add_entry_edge("step_one")
        .unwrap()
        .add_edge("step_one", "step_two")
        .unwrap()
        .add_finish_edge("step_two")
        .unwrap();

        let compiled = g.compile().unwrap();
        let runner = DurableWorkflowRunner::new_in_memory(compiled);
        let base_report = runner
            .start_run(
                "sim-thread",
                SimState {
                    multiplier: 2,
                    value: 5,
                },
                ExecutionConfig::default(),
            )
            .await
            .unwrap();
        assert_eq!(base_report.final_state.value, 30);

        let tt = TimeTravelEngine::from_durable_runner(&runner);

        // 1. Verify strict deterministic replay matches original run bit-for-bit.
        let replay = tt
            .replay_and_verify_run(&base_report.run_id, ExecutionConfig::default())
            .await
            .unwrap();
        assert!(replay.deterministic_match);
        assert_eq!(replay.supersteps_replayed, 2);

        // 2. Fork at superstep 1 (right after `step_one`, before `step_two`) with counterfactual multiplier=5!
        let step1_ckpt = runner
            .checkpoint_store()
            .get_at_superstep(&base_report.run_id, SuperstepIndex(1))
            .unwrap()
            .unwrap();
        let fork_req = StateForkRequest::new()
            .with_patch(StatePatch::new().set("multiplier", 5).unwrap())
            .with_reason("what_if_5x");

        let (fork_handle, fork_report) = tt
            .fork_and_execute(&step1_ckpt.checkpoint_id, fork_req, ExecutionConfig::default())
            .await
            .unwrap();
        assert_eq!(fork_report.final_state.value, 75);

        let cmp = tt
            .compare_timelines(&base_report.run_id, &fork_handle.forked_run_id)
            .unwrap();
        assert_eq!(
            cmp.common_ancestor_checkpoint,
            Some(step1_ckpt.checkpoint_id)
        );
        assert_eq!(cmp.channel_differences.len(), 2);
    }
}
