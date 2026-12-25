use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::workflow_graph::error::{BudgetError, WorkflowResult};
use crate::workflow_graph::types::{NodeId, NodeMetadata, SuperstepIndex};

/// Default upper bound on Pregel supersteps to prevent unbounded cyclic runaway.
pub const DEFAULT_MAX_SUPERSTEPS: u64 = 128;
/// Default maximum concurrent node tasks spawned inside a single superstep.
pub const DEFAULT_MAX_CONCURRENCY: usize = 16;

/// Structured cause recorded when cooperative cancellation fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    ExternalRequest { message: String },
    WorkflowDeadlineExceeded { limit_ms: u64, elapsed_ms: u64 },
    SuperstepTimeout { superstep: u64, limit_ms: u64 },
    NodeTimeout { node_id: String, superstep: u64, limit_ms: u64 },
    SiblingNodeFailed { failed_node: String, superstep: u64 },
    MaxSuperstepsReached { max_supersteps: u64 },
    QuotaExhausted { dimension: String },
}

impl CancelReason {
    pub fn summary(&self) -> String {
        match self {
            Self::ExternalRequest { message } => format!("external request: {message}"),
            Self::WorkflowDeadlineExceeded {
                limit_ms,
                elapsed_ms,
            } => format!("workflow deadline exceeded ({elapsed_ms}ms > {limit_ms}ms)"),
            Self::SuperstepTimeout {
                superstep,
                limit_ms,
            } => format!("superstep {superstep} timed out ({limit_ms}ms)"),
            Self::NodeTimeout {
                node_id,
                superstep,
                limit_ms,
            } => format!("node `{node_id}` timed out at superstep {superstep} ({limit_ms}ms)"),
            Self::SiblingNodeFailed {
                failed_node,
                superstep,
            } => format!("sibling node `{failed_node}` failed in superstep {superstep}"),
            Self::MaxSuperstepsReached { max_supersteps } => {
                format!("max supersteps ({max_supersteps}) reached")
            }
            Self::QuotaExhausted { dimension } => format!("resource quota exhausted: {dimension}"),
        }
    }
}

/// Declarative execution budget and timeout limits governing a workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionBudget {
    pub max_supersteps: u64,
    pub max_node_invocations: Option<u64>,
    pub workflow_timeout: Option<Duration>,
    pub superstep_timeout: Option<Duration>,
    pub default_node_timeout: Option<Duration>,
    #[serde(default)]
    pub node_timeout_overrides: BTreeMap<NodeId, Duration>,
    pub max_tokens: Option<u64>,
    pub max_cost_micros: Option<u64>,
    /// Percentage threshold (1..=99) at which soft budget warnings are flagged.
    pub soft_warning_percent: u8,
}

impl Default for ExecutionBudget {
    fn default() -> Self {
        Self {
            max_supersteps: DEFAULT_MAX_SUPERSTEPS,
            max_node_invocations: Some(2_048),
            workflow_timeout: Some(Duration::from_secs(300)),
            superstep_timeout: Some(Duration::from_secs(60)),
            default_node_timeout: Some(Duration::from_secs(30)),
            node_timeout_overrides: BTreeMap::new(),
            max_tokens: None,
            max_cost_micros: None,
            soft_warning_percent: 80,
        }
    }
}

impl ExecutionBudget {
    pub fn unbounded_steps(max_supersteps: u64) -> Self {
        Self {
            max_supersteps: max_supersteps.max(1),
            max_node_invocations: None,
            workflow_timeout: None,
            superstep_timeout: None,
            default_node_timeout: None,
            node_timeout_overrides: BTreeMap::new(),
            max_tokens: None,
            max_cost_micros: None,
            soft_warning_percent: 85,
        }
    }

    pub fn with_max_supersteps(mut self, max_supersteps: u64) -> Self {
        self.max_supersteps = max_supersteps.max(1);
        self
    }

    pub fn with_max_node_invocations(mut self, limit: u64) -> Self {
        self.max_node_invocations = Some(limit.max(1));
        self
    }

    pub fn with_workflow_timeout(mut self, timeout: Duration) -> Self {
        self.workflow_timeout = Some(timeout);
        self
    }

    pub fn without_workflow_timeout(mut self) -> Self {
        self.workflow_timeout = None;
        self
    }

    pub fn with_superstep_timeout(mut self, timeout: Duration) -> Self {
        self.superstep_timeout = Some(timeout);
        self
    }

    pub fn with_default_node_timeout(mut self, timeout: Duration) -> Self {
        self.default_node_timeout = Some(timeout);
        self
    }

    pub fn with_node_timeout(mut self, node: NodeId, timeout: Duration) -> Self {
        self.node_timeout_overrides.insert(node, timeout);
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    pub fn with_max_cost_micros(mut self, max_cost_micros: u64) -> Self {
        self.max_cost_micros = Some(max_cost_micros);
        self
    }

    pub fn configured_node_timeout(&self, node: &NodeId) -> Option<Duration> {
        self.node_timeout_overrides
            .get(node)
            .copied()
            .or(self.default_node_timeout)
    }
}

/// Point-in-time accounting snapshot of consumed resources vs configured caps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetUsageSnapshot {
    pub supersteps_executed: u64,
    pub max_supersteps: u64,
    pub node_invocations: u64,
    pub max_node_invocations: Option<u64>,
    pub tokens_consumed: u64,
    pub max_tokens: Option<u64>,
    pub cost_micros_consumed: u64,
    pub max_cost_micros: Option<u64>,
    pub elapsed_ms: u64,
    pub remaining_workflow_ms: Option<u64>,
    pub soft_warning_triggered: bool,
    pub cancelled: bool,
    pub cancel_reason: Option<CancelReason>,
}

struct ControllerInner {
    budget: ExecutionBudget,
    started_at: Instant,
    root_token: CancellationToken,
    cancel_reason: Mutex<Option<CancelReason>>,
    supersteps_executed: AtomicU64,
    node_invocations: AtomicU64,
    tokens_consumed: AtomicU64,
    cost_micros_consumed: AtomicU64,
    soft_warning_triggered: AtomicBool,
}

/// Thread-safe hierarchical cancellation and resource budget enforcement controller.
#[derive(Clone)]
pub struct BudgetController {
    inner: Arc<ControllerInner>,
}

impl std::fmt::Debug for BudgetController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetController")
            .field("budget", &self.inner.budget)
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl BudgetController {
    pub fn new(budget: ExecutionBudget) -> Self {
        Self::with_parent_token(budget, CancellationToken::new())
    }

    pub fn with_parent_token(budget: ExecutionBudget, parent_token: CancellationToken) -> Self {
        Self {
            inner: Arc::new(ControllerInner {
                budget,
                started_at: Instant::now(),
                root_token: parent_token,
                cancel_reason: Mutex::new(None),
                supersteps_executed: AtomicU64::new(0),
                node_invocations: AtomicU64::new(0),
                tokens_consumed: AtomicU64::new(0),
                cost_micros_consumed: AtomicU64::new(0),
                soft_warning_triggered: AtomicBool::new(false),
            }),
        }
    }

    pub fn budget(&self) -> &ExecutionBudget {
        &self.inner.budget
    }

    pub fn root_token(&self) -> &CancellationToken {
        &self.inner.root_token
    }

    /// Creates a child token scoped to a single superstep or node task.
    pub fn child_token(&self) -> CancellationToken {
        self.inner.root_token.child_token()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.root_token.is_cancelled()
    }

    /// Triggers cooperative cancellation across all active node tasks if not already cancelled.
    pub fn cancel(&self, reason: CancelReason) {
        if let Ok(mut slot) = self.inner.cancel_reason.lock()
            && slot.is_none()
        {
            *slot = Some(reason);
        }
        self.inner.root_token.cancel();
    }

    pub fn cancel_external(&self, message: impl Into<String>) {
        self.cancel(CancelReason::ExternalRequest {
            message: message.into(),
        });
    }

    pub fn cancel_reason(&self) -> Option<CancelReason> {
        self.inner
            .cancel_reason
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub fn elapsed(&self) -> Duration {
        self.inner.started_at.elapsed()
    }

    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Remaining wall-clock workflow budget, returning `Some(Duration::ZERO)` if already expired.
    pub fn remaining_workflow_time(&self) -> Option<Duration> {
        let limit = self.inner.budget.workflow_timeout?;
        Some(limit.saturating_sub(self.elapsed()))
    }

    /// Computes the effective timeout for `node` inside a superstep that started at `step_start`,
    /// clamping to `min(node_timeout, superstep_remaining, workflow_remaining)`.
    pub fn effective_node_timeout(&self, node: &NodeId, step_start: Instant) -> Option<Duration> {
        let mut candidates = Vec::with_capacity(3);
        if let Some(node_limit) = self.inner.budget.configured_node_timeout(node) {
            candidates.push(node_limit);
        }
        if let Some(step_limit) = self.inner.budget.superstep_timeout {
            candidates.push(step_limit.saturating_sub(step_start.elapsed()));
        }
        if let Some(wf_rem) = self.remaining_workflow_time() {
            candidates.push(wf_rem);
        }
        candidates.into_iter().min()
    }

    /// Validates cancellation, workflow deadline, and superstep cap before starting `superstep`.
    pub fn check_superstep_entry(&self, superstep: SuperstepIndex) -> WorkflowResult<()> {
        self.ensure_not_cancelled()?;

        if let Some(limit) = self.inner.budget.workflow_timeout {
            let elapsed = self.elapsed();
            if elapsed >= limit {
                let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
                let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                self.cancel(CancelReason::WorkflowDeadlineExceeded {
                    limit_ms,
                    elapsed_ms,
                });
                return Err(BudgetError::WorkflowTimeout {
                    elapsed_ms,
                    limit_ms,
                }
                .into());
            }
        }

        if superstep.as_u64() >= self.inner.budget.max_supersteps {
            let max_steps = self.inner.budget.max_supersteps;
            self.cancel(CancelReason::MaxSuperstepsReached {
                max_supersteps: max_steps,
            });
            return Err(BudgetError::MaxSuperstepsExceeded {
                max_supersteps: max_steps,
            }
            .into());
        }

        self.update_soft_warning_flag();
        Ok(())
    }

    /// Marks one completed superstep in the controller's telemetry counter.
    pub fn record_superstep_completed(&self) {
        self.inner
            .supersteps_executed
            .fetch_add(1, Ordering::Relaxed);
        self.update_soft_warning_flag();
    }

    /// Reserves capacity for executing one node invocation (checking invocation & estimated cost caps).
    pub fn reserve_node_execution(&self, metadata: &NodeMetadata) -> WorkflowResult<()> {
        self.ensure_not_cancelled()?;

        let prev_invocations = self
            .inner
            .node_invocations
            .fetch_add(1, Ordering::SeqCst);
        let new_invocations = prev_invocations.saturating_add(1);
        if let Some(max_inv) = self.inner.budget.max_node_invocations
            && new_invocations > max_inv
        {
            self.cancel(CancelReason::QuotaExhausted {
                dimension: "node_invocations".to_owned(),
            });
            return Err(BudgetError::MaxNodeInvocationsExceeded {
                used: new_invocations,
                max_invocations: max_inv,
            }
            .into());
        }

        if metadata.estimated_cost_micros > 0 {
            self.consume_cost_micros(metadata.estimated_cost_micros)?;
        }
        Ok(())
    }

    /// Charges actual token consumption reported by a node execution output.
    pub fn consume_tokens(&self, tokens: u64) -> WorkflowResult<()> {
        if tokens == 0 {
            return Ok(());
        }
        let prev = self.inner.tokens_consumed.fetch_add(tokens, Ordering::SeqCst);
        let total = prev.saturating_add(tokens);
        if let Some(limit) = self.inner.budget.max_tokens
            && total > limit
        {
            let remaining = limit.saturating_sub(prev);
            self.cancel(CancelReason::QuotaExhausted {
                dimension: "tokens".to_owned(),
            });
            return Err(BudgetError::TokenBudgetExhausted {
                requested: tokens,
                remaining,
                limit,
            }
            .into());
        }
        self.update_soft_warning_flag();
        Ok(())
    }

    /// Charges actual compute/API cost micro-units reported by a node execution output.
    pub fn consume_cost_micros(&self, micros: u64) -> WorkflowResult<()> {
        if micros == 0 {
            return Ok(());
        }
        let prev = self
            .inner
            .cost_micros_consumed
            .fetch_add(micros, Ordering::SeqCst);
        let total = prev.saturating_add(micros);
        if let Some(limit) = self.inner.budget.max_cost_micros
            && total > limit
        {
            self.cancel(CancelReason::QuotaExhausted {
                dimension: "cost_micros".to_owned(),
            });
            return Err(BudgetError::CostBudgetExhausted {
                used_micros: total,
                limit_micros: limit,
            }
            .into());
        }
        self.update_soft_warning_flag();
        Ok(())
    }

    pub fn ensure_not_cancelled(&self) -> WorkflowResult<()> {
        if self.inner.root_token.is_cancelled() {
            let reason = self
                .cancel_reason()
                .map_or_else(|| "cancelled via parent token".to_owned(), |r| r.summary());
            return Err(BudgetError::Cancelled { reason }.into());
        }
        Ok(())
    }

    fn update_soft_warning_flag(&self) {
        let pct = u64::from(self.inner.budget.soft_warning_percent.clamp(1, 99));
        let steps = self.inner.supersteps_executed.load(Ordering::Relaxed);
        let max_steps = self.inner.budget.max_supersteps.max(1);
        let mut warn = steps.saturating_mul(100) >= max_steps.saturating_mul(pct);

        if let Some(limit) = self.inner.budget.max_tokens.filter(|&l| l > 0) {
            let used = self.inner.tokens_consumed.load(Ordering::Relaxed);
            warn |= used.saturating_mul(100) >= limit.saturating_mul(pct);
        }
        if let Some(limit) = self.inner.budget.max_cost_micros.filter(|&l| l > 0) {
            let used = self.inner.cost_micros_consumed.load(Ordering::Relaxed);
            warn |= used.saturating_mul(100) >= limit.saturating_mul(pct);
        }
        if warn {
            self.inner
                .soft_warning_triggered
                .store(true, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> BudgetUsageSnapshot {
        let rem_ms = self
            .remaining_workflow_time()
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        BudgetUsageSnapshot {
            supersteps_executed: self.inner.supersteps_executed.load(Ordering::Relaxed),
            max_supersteps: self.inner.budget.max_supersteps,
            node_invocations: self.inner.node_invocations.load(Ordering::Relaxed),
            max_node_invocations: self.inner.budget.max_node_invocations,
            tokens_consumed: self.inner.tokens_consumed.load(Ordering::Relaxed),
            max_tokens: self.inner.budget.max_tokens,
            cost_micros_consumed: self.inner.cost_micros_consumed.load(Ordering::Relaxed),
            max_cost_micros: self.inner.budget.max_cost_micros,
            elapsed_ms: self.elapsed_ms(),
            remaining_workflow_ms: rem_ms,
            soft_warning_triggered: self.inner.soft_warning_triggered.load(Ordering::Relaxed),
            cancelled: self.is_cancelled(),
            cancel_reason: self.cancel_reason(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_clamps_effective_node_timeout_and_enforces_tokens() {
        let node = NodeId::user("planner").unwrap();
        let budget = ExecutionBudget::default()
            .with_workflow_timeout(Duration::from_secs(5))
            .with_superstep_timeout(Duration::from_secs(3))
            .with_node_timeout(node.clone(), Duration::from_secs(10))
            .with_max_tokens(1_000);
        let controller = BudgetController::new(budget);

        let clamped = controller
            .effective_node_timeout(&node, Instant::now())
            .unwrap();
        assert!(clamped <= Duration::from_secs(3));

        controller.consume_tokens(850).unwrap();
        assert!(controller.snapshot().soft_warning_triggered);

        let err = controller.consume_tokens(200).unwrap_err();
        assert_eq!(
            err.class(),
            crate::workflow_graph::error::ErrorClass::CapacityExceeded
        );
        assert!(controller.is_cancelled());
    }
}
