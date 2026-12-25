use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::workflow_graph::budget::BudgetUsageSnapshot;
use crate::workflow_graph::error::WorkflowResult;
use crate::workflow_graph::state_store::{GraphStateView, StateDiff};
use crate::workflow_graph::types::{
    NodeExecutionMetric, NodeId, RunId, RunStatus, StateFingerprint, SuperstepIndex,
    SuperstepMetrics, WorkflowId, current_epoch_ms,
};

/// Structured lifecycle event emitted during a Pregel workflow execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event_kind", rename_all = "snake_case")]
pub enum LifecycleTraceEvent {
    RunStarted {
        workflow_id: WorkflowId,
        run_id: RunId,
        timestamp_ms: u64,
        initial_fingerprint: StateFingerprint,
    },
    SuperstepStarted {
        run_id: RunId,
        superstep: SuperstepIndex,
        frontier: Vec<NodeId>,
        timestamp_ms: u64,
    },
    NodeStarted {
        run_id: RunId,
        superstep: SuperstepIndex,
        node_id: NodeId,
        attempt: u32,
        timestamp_ms: u64,
    },
    NodeCompleted {
        run_id: RunId,
        metric: NodeExecutionMetric,
    },
    SuperstepCommitted {
        run_id: RunId,
        metrics: SuperstepMetrics,
        diff: StateDiff,
    },
    RunFinished {
        workflow_id: WorkflowId,
        run_id: RunId,
        status: RunStatus,
        total_supersteps: u64,
        final_fingerprint: StateFingerprint,
        budget: BudgetUsageSnapshot,
        timestamp_ms: u64,
    },
}

/// Asynchronous lifecycle observer invoked at well-defined BSP superstep boundaries.
/// Serves as the extension seam for durable checkpointing, event-sourced journaling,
/// execution timeline profiling, and real-time streaming event buses.
#[async_trait]
pub trait SuperstepObserver: Send + Sync {
    async fn on_run_started(
        &self,
        _workflow_id: &WorkflowId,
        _run_id: &RunId,
        _initial_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        Ok(())
    }

    async fn on_superstep_started(
        &self,
        _run_id: &RunId,
        _superstep: SuperstepIndex,
        _frontier: &[NodeId],
        _state_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        Ok(())
    }

    async fn on_node_started(
        &self,
        _run_id: &RunId,
        _superstep: SuperstepIndex,
        _node_id: &NodeId,
        _attempt: u32,
    ) -> WorkflowResult<()> {
        Ok(())
    }

    async fn on_node_completed(
        &self,
        _run_id: &RunId,
        _metric: &NodeExecutionMetric,
    ) -> WorkflowResult<()> {
        Ok(())
    }

    async fn on_superstep_committed(
        &self,
        _run_id: &RunId,
        _metrics: &SuperstepMetrics,
        _diff: &StateDiff,
        _post_commit_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        Ok(())
    }

    async fn on_run_finished(
        &self,
        _workflow_id: &WorkflowId,
        _run_id: &RunId,
        _status: RunStatus,
        _final_view: &GraphStateView,
        _budget: &BudgetUsageSnapshot,
    ) -> WorkflowResult<()> {
        Ok(())
    }
}

/// Fan-out dispatcher invoking multiple registered `SuperstepObserver`s sequentially.
#[derive(Clone, Default)]
pub struct ObserverChain {
    observers: Vec<Arc<dyn SuperstepObserver>>,
}

impl std::fmt::Debug for ObserverChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObserverChain")
            .field("observer_count", &self.observers.len())
            .finish()
    }
}

impl ObserverChain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, observer: Arc<dyn SuperstepObserver>) {
        self.observers.push(observer);
    }

    pub fn is_empty(&self) -> bool {
        self.observers.is_empty()
    }

    pub async fn emit_run_started(
        &self,
        workflow_id: &WorkflowId,
        run_id: &RunId,
        initial_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        for obs in &self.observers {
            obs.on_run_started(workflow_id, run_id, initial_view).await?;
        }
        Ok(())
    }

    pub async fn emit_superstep_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        frontier: &[NodeId],
        view: &GraphStateView,
    ) -> WorkflowResult<()> {
        for obs in &self.observers {
            obs.on_superstep_started(run_id, superstep, frontier, view)
                .await?;
        }
        Ok(())
    }

    pub async fn emit_node_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        attempt: u32,
    ) -> WorkflowResult<()> {
        for obs in &self.observers {
            obs.on_node_started(run_id, superstep, node_id, attempt)
                .await?;
        }
        Ok(())
    }

    pub async fn emit_node_completed(
        &self,
        run_id: &RunId,
        metric: &NodeExecutionMetric,
    ) -> WorkflowResult<()> {
        for obs in &self.observers {
            obs.on_node_completed(run_id, metric).await?;
        }
        Ok(())
    }

    pub async fn emit_superstep_committed(
        &self,
        run_id: &RunId,
        metrics: &SuperstepMetrics,
        diff: &StateDiff,
        post_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        for obs in &self.observers {
            obs.on_superstep_committed(run_id, metrics, diff, post_view)
                .await?;
        }
        Ok(())
    }

    pub async fn emit_run_finished(
        &self,
        workflow_id: &WorkflowId,
        run_id: &RunId,
        status: RunStatus,
        final_view: &GraphStateView,
        budget: &BudgetUsageSnapshot,
    ) -> WorkflowResult<()> {
        for obs in &self.observers {
            obs.on_run_finished(workflow_id, run_id, status, final_view, budget)
                .await?;
        }
        Ok(())
    }
}

/// Thread-safe in-memory trace recorder capturing `LifecycleTraceEvent`s for testing and inspection.
#[derive(Debug, Clone, Default)]
pub struct InMemoryTraceObserver {
    events: Arc<Mutex<Vec<LifecycleTraceEvent>>>,
}

impl InMemoryTraceObserver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot_events(&self) -> Vec<LifecycleTraceEvent> {
        self.events
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.events.lock() {
            guard.clear();
        }
    }

    fn record(&self, event: LifecycleTraceEvent) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(event);
        }
    }
}

#[async_trait]
impl SuperstepObserver for InMemoryTraceObserver {
    async fn on_run_started(
        &self,
        workflow_id: &WorkflowId,
        run_id: &RunId,
        initial_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        self.record(LifecycleTraceEvent::RunStarted {
            workflow_id: workflow_id.clone(),
            run_id: run_id.clone(),
            timestamp_ms: current_epoch_ms(),
            initial_fingerprint: initial_view.fingerprint().clone(),
        });
        Ok(())
    }

    async fn on_superstep_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        frontier: &[NodeId],
        _state_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        self.record(LifecycleTraceEvent::SuperstepStarted {
            run_id: run_id.clone(),
            superstep,
            frontier: frontier.to_vec(),
            timestamp_ms: current_epoch_ms(),
        });
        Ok(())
    }

    async fn on_node_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        attempt: u32,
    ) -> WorkflowResult<()> {
        self.record(LifecycleTraceEvent::NodeStarted {
            run_id: run_id.clone(),
            superstep,
            node_id: node_id.clone(),
            attempt,
            timestamp_ms: current_epoch_ms(),
        });
        Ok(())
    }

    async fn on_node_completed(
        &self,
        run_id: &RunId,
        metric: &NodeExecutionMetric,
    ) -> WorkflowResult<()> {
        self.record(LifecycleTraceEvent::NodeCompleted {
            run_id: run_id.clone(),
            metric: metric.clone(),
        });
        Ok(())
    }

    async fn on_superstep_committed(
        &self,
        run_id: &RunId,
        metrics: &SuperstepMetrics,
        diff: &StateDiff,
        _post_commit_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        self.record(LifecycleTraceEvent::SuperstepCommitted {
            run_id: run_id.clone(),
            metrics: metrics.clone(),
            diff: diff.clone(),
        });
        Ok(())
    }

    async fn on_run_finished(
        &self,
        workflow_id: &WorkflowId,
        run_id: &RunId,
        status: RunStatus,
        final_view: &GraphStateView,
        budget: &BudgetUsageSnapshot,
    ) -> WorkflowResult<()> {
        self.record(LifecycleTraceEvent::RunFinished {
            workflow_id: workflow_id.clone(),
            run_id: run_id.clone(),
            status,
            total_supersteps: budget.supersteps_executed,
            final_fingerprint: final_view.fingerprint().clone(),
            budget: budget.clone(),
            timestamp_ms: current_epoch_ms(),
        });
        Ok(())
    }
}
