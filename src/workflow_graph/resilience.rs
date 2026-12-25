use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::workflow_graph::dead_letter::{DeadLetterEntry, DeadLetterQueueStore};
use crate::workflow_graph::error::{BudgetError, ErrorClass, ExecutionError, WorkflowError, WorkflowResult};
use crate::workflow_graph::graph::StateGraph;
use crate::workflow_graph::registry::{
    NodeExecutionOutput, NodeExecutionRequest, RawNodeHandler, RoutingDirective,
};
use crate::workflow_graph::types::{NodeId, NodeMetadata, StatePatch, TypedState};

/// Deterministic backoff schedule used between per-node retry attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum BackoffSchedule {
    Constant {
        delay: Duration,
    },
    Exponential {
        initial: Duration,
        /// Fixed-point multiplier scaled by 100 (e.g., `200` = 2.0x per attempt).
        multiplier_pct: u32,
        max_delay: Duration,
    },
    /// AWS-style decorrelated jitter computed deterministically via SplitMix64 seeded from
    /// `(seed, superstep, attempt)` so replays remain reproducible without global RNG state.
    DecorrelatedJitter {
        base: Duration,
        cap: Duration,
        seed: u64,
    },
}

impl Default for BackoffSchedule {
    fn default() -> Self {
        Self::Exponential {
            initial: Duration::from_millis(50),
            multiplier_pct: 200,
            max_delay: Duration::from_secs(2),
        }
    }
}

impl BackoffSchedule {
    pub fn compute_delay(&self, superstep: u64, attempt: u32) -> Duration {
        match *self {
            Self::Constant { delay } => delay,
            Self::Exponential {
                initial,
                multiplier_pct,
                max_delay,
            } => {
                let factor = multiplier_pct.max(100);
                let mut micros = u64::try_from(initial.as_micros()).unwrap_or(u64::MAX);
                for _ in 1..attempt {
                    micros = micros
                        .saturating_mul(u64::from(factor))
                        .saturating_div(100);
                }
                Duration::from_micros(micros).min(max_delay)
            }
            Self::DecorrelatedJitter { base, cap, seed } => {
                let base_us = u64::try_from(base.as_micros()).unwrap_or(1).max(1);
                let cap_us = u64::try_from(cap.as_micros()).unwrap_or(base_us).max(base_us);
                let exp_cap = base_us
                    .saturating_mul(1u64 << attempt.min(20))
                    .min(cap_us);
                let span = exp_cap.saturating_sub(base_us).saturating_add(1);
                let mixed = splitmix64(
                    seed ^ superstep.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(attempt),
                );
                let chosen_us = base_us.saturating_add(mixed % span);
                Duration::from_micros(chosen_us)
            }
        }
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Per-node retry configuration governing transient failure recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRetryPolicy {
    pub max_attempts: u32,
    pub backoff: BackoffSchedule,
    pub retry_on_timeout: bool,
    pub retry_deterministic_errors: bool,
    pub per_attempt_timeout: Option<Duration>,
}

impl Default for NodeRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            backoff: BackoffSchedule::default(),
            retry_on_timeout: true,
            retry_deterministic_errors: false,
            per_attempt_timeout: None,
        }
    }
}

impl NodeRetryPolicy {
    pub fn no_retry() -> Self {
        Self {
            max_attempts: 1,
            ..Self::default()
        }
    }

    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }

    pub fn with_backoff(mut self, backoff: BackoffSchedule) -> Self {
        self.backoff = backoff;
        self
    }

    pub fn with_per_attempt_timeout(mut self, timeout: Duration) -> Self {
        self.per_attempt_timeout = Some(timeout);
        self
    }

    pub fn with_retry_deterministic(mut self, allow: bool) -> Self {
        self.retry_deterministic_errors = allow;
        self
    }

    pub fn is_eligible(&self, err: &WorkflowError) -> bool {
        match err.class() {
            ErrorClass::Transient => true,
            ErrorClass::TimedOut => self.retry_on_timeout,
            ErrorClass::Deterministic => self.retry_deterministic_errors,
            ErrorClass::Cancelled
            | ErrorClass::Interrupted
            | ErrorClass::CapacityExceeded
            | ErrorClass::InvalidStateUpdate
            | ErrorClass::TopologyViolation
            | ErrorClass::StorageFailure => false,
        }
    }
}

/// Configuration for a three-state (`Closed -> Open -> HalfOpen`) per-node circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitBreakerPolicy {
    pub consecutive_failure_threshold: u32,
    pub open_cooldown: Duration,
    pub half_open_required_successes: u32,
}

impl Default for CircuitBreakerPolicy {
    fn default() -> Self {
        Self {
            consecutive_failure_threshold: 5,
            open_cooldown: Duration::from_secs(15),
            half_open_required_successes: 2,
        }
    }
}

/// Observable state of a `NodeCircuitBreaker`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitBreakerStatus {
    Closed { consecutive_failures: u32 },
    Open { remaining_cooldown_ms: u64, last_error: String },
    HalfOpen { consecutive_successes: u32 },
}

#[derive(Debug)]
enum BreakerInternalState {
    Closed {
        consecutive_failures: u32,
    },
    Open {
        opened_at: Instant,
        last_error: String,
    },
    HalfOpen {
        probe_in_flight: bool,
        consecutive_successes: u32,
    },
}

/// Thread-safe three-state circuit breaker guarding unstable external tool/model nodes.
#[derive(Clone)]
pub struct NodeCircuitBreaker {
    policy: CircuitBreakerPolicy,
    state: Arc<Mutex<BreakerInternalState>>,
}

impl std::fmt::Debug for NodeCircuitBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeCircuitBreaker")
            .field("policy", &self.policy)
            .field("status", &self.status())
            .finish()
    }
}

impl NodeCircuitBreaker {
    pub fn new(policy: CircuitBreakerPolicy) -> Self {
        Self {
            policy,
            state: Arc::new(Mutex::new(BreakerInternalState::Closed {
                consecutive_failures: 0,
            })),
        }
    }

    /// Checks whether a call is permitted right now, transitioning `Open -> HalfOpen`
    /// once `open_cooldown` elapses.
    pub fn acquire_permission(&self, node_id: &NodeId, superstep: u64) -> WorkflowResult<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| WorkflowError::persistence("circuit breaker mutex poisoned"))?;

        match &mut *guard {
            BreakerInternalState::Closed { .. } => Ok(()),
            BreakerInternalState::Open {
                opened_at,
                last_error,
            } => {
                let elapsed = opened_at.elapsed();
                if elapsed >= self.policy.open_cooldown {
                    *guard = BreakerInternalState::HalfOpen {
                        probe_in_flight: true,
                        consecutive_successes: 0,
                    };
                    Ok(())
                } else {
                    let rem_ms = u64::try_from(
                        self.policy.open_cooldown.saturating_sub(elapsed).as_millis(),
                    )
                    .unwrap_or(u64::MAX);
                    Err(WorkflowError::execution(ExecutionError::NodeFailed {
                        node_id: node_id.as_str().to_owned(),
                        superstep,
                        retryable: false,
                        message: format!(
                            "circuit breaker OPEN for `{node_id}` ({rem_ms}ms remaining; last error: {last_error})"
                        ),
                    }))
                }
            }
            BreakerInternalState::HalfOpen {
                probe_in_flight, ..
            } => {
                if *probe_in_flight {
                    Err(WorkflowError::execution(ExecutionError::NodeFailed {
                        node_id: node_id.as_str().to_owned(),
                        superstep,
                        retryable: true,
                        message: format!(
                            "circuit breaker HALF-OPEN probe already in flight for `{node_id}`"
                        ),
                    }))
                } else {
                    *probe_in_flight = true;
                    Ok(())
                }
            }
        }
    }

    pub fn record_success(&self) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        match &mut *guard {
            BreakerInternalState::Closed {
                consecutive_failures,
            } => {
                *consecutive_failures = 0;
            }
            BreakerInternalState::HalfOpen {
                probe_in_flight,
                consecutive_successes,
            } => {
                *probe_in_flight = false;
                *consecutive_successes += 1;
                if *consecutive_successes >= self.policy.half_open_required_successes.max(1) {
                    *guard = BreakerInternalState::Closed {
                        consecutive_failures: 0,
                    };
                }
            }
            BreakerInternalState::Open { .. } => {}
        }
    }

    pub fn record_failure(&self, error_msg: String) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        match &mut *guard {
            BreakerInternalState::Closed {
                consecutive_failures,
            } => {
                *consecutive_failures += 1;
                if *consecutive_failures >= self.policy.consecutive_failure_threshold.max(1) {
                    *guard = BreakerInternalState::Open {
                        opened_at: Instant::now(),
                        last_error: error_msg,
                    };
                }
            }
            BreakerInternalState::HalfOpen { .. } => {
                *guard = BreakerInternalState::Open {
                    opened_at: Instant::now(),
                    last_error: error_msg,
                };
            }
            BreakerInternalState::Open { last_error, .. } => {
                *last_error = error_msg;
            }
        }
    }

    pub fn reset(&self) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = BreakerInternalState::Closed {
                consecutive_failures: 0,
            };
        }
    }

    pub fn status(&self) -> CircuitBreakerStatus {
        let Ok(guard) = self.state.lock() else {
            return CircuitBreakerStatus::Closed {
                consecutive_failures: 0,
            };
        };
        match &*guard {
            BreakerInternalState::Closed {
                consecutive_failures,
            } => CircuitBreakerStatus::Closed {
                consecutive_failures: *consecutive_failures,
            },
            BreakerInternalState::Open {
                opened_at,
                last_error,
            } => {
                let rem = self
                    .policy
                    .open_cooldown
                    .saturating_sub(opened_at.elapsed());
                CircuitBreakerStatus::Open {
                    remaining_cooldown_ms: u64::try_from(rem.as_millis()).unwrap_or(u64::MAX),
                    last_error: last_error.clone(),
                }
            }
            BreakerInternalState::HalfOpen {
                consecutive_successes,
                ..
            } => CircuitBreakerStatus::HalfOpen {
                consecutive_successes: *consecutive_successes,
            },
        }
    }
}

/// Graceful degradation fallback invoked after retries exhaust or when the circuit breaker is open.
#[derive(Clone)]
pub enum FallbackAction {
    /// Emit a static default `StatePatch` and continue along normal graph edges.
    StaticPatch(StatePatch),
    /// Delegate execution to a backup `RawNodeHandler` (e.g., secondary LLM or cached heuristic).
    BackupHandler(Arc<dyn RawNodeHandler>),
    /// Apply an optional error-context `StatePatch` and jump directly to `recovery_nodes`.
    RedirectToRecoveryNodes {
        error_patch: StatePatch,
        recovery_nodes: Vec<NodeId>,
    },
}

/// Composable resilience decorator adding per-node retries, circuit-breaker fast-fail,
/// dead-letter queue quarantine capture, and fallback degradation to any `RawNodeHandler`.
pub struct ResilientNode {
    primary: Arc<dyn RawNodeHandler>,
    retry_policy: NodeRetryPolicy,
    circuit_breaker: Option<NodeCircuitBreaker>,
    fallback: Option<FallbackAction>,
    dlq: Option<Arc<dyn DeadLetterQueueStore>>,
}

impl ResilientNode {
    pub fn new(primary: Arc<dyn RawNodeHandler>) -> Self {
        Self {
            primary,
            retry_policy: NodeRetryPolicy::default(),
            circuit_breaker: None,
            fallback: None,
            dlq: None,
        }
    }

    pub fn with_retry_policy(mut self, policy: NodeRetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    pub fn with_circuit_breaker(mut self, breaker: NodeCircuitBreaker) -> Self {
        self.circuit_breaker = Some(breaker);
        self
    }

    pub fn with_fallback(mut self, fallback: FallbackAction) -> Self {
        self.fallback = Some(fallback);
        self
    }

    pub fn with_dead_letter_queue(mut self, dlq: Arc<dyn DeadLetterQueueStore>) -> Self {
        self.dlq = Some(dlq);
        self
    }

    async fn handle_terminal_failure(
        &self,
        request: NodeExecutionRequest,
        attempts_made: u32,
        terminal_error: WorkflowError,
    ) -> WorkflowResult<NodeExecutionOutput> {
        if let Some(dlq) = &self.dlq {
            let entry = DeadLetterEntry::from_failed_request(
                &request,
                attempts_made,
                &terminal_error,
            );
            let _ = dlq.enqueue(&entry);
        }

        match &self.fallback {
            None => Err(terminal_error),
            Some(FallbackAction::StaticPatch(patch)) => Ok(
                NodeExecutionOutput::from_patch(patch.clone()).with_artifact(
                    "fallback_activated",
                    serde_json::json!({
                        "attempts": attempts_made,
                        "primary_error": terminal_error.to_string(),
                    }),
                ),
            ),
            Some(FallbackAction::BackupHandler(backup)) => {
                let mut out = backup.execute(request).await?;
                out.artifacts.insert(
                    "fallback_activated".to_owned(),
                    serde_json::json!({
                        "attempts": attempts_made,
                        "primary_error": terminal_error.to_string(),
                    }),
                );
                Ok(out)
            }
            Some(FallbackAction::RedirectToRecoveryNodes {
                error_patch,
                recovery_nodes,
            }) => Ok(NodeExecutionOutput::from_patch(error_patch.clone())
                .with_directive(RoutingDirective::JumpTo(recovery_nodes.clone()))
                .with_artifact(
                    "fallback_redirected",
                    serde_json::json!({
                        "attempts": attempts_made,
                        "primary_error": terminal_error.to_string(),
                    }),
                )),
        }
    }
}

#[async_trait]
impl RawNodeHandler for ResilientNode {
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        let step_u64 = request.superstep.as_u64();

        if let Some(cb) = &self.circuit_breaker
            && let Err(open_err) = cb.acquire_permission(&request.node_id, step_u64)
        {
            return self.handle_terminal_failure(request, 0, open_err).await;
        }

        let max_attempts = self.retry_policy.max_attempts.max(1);
        let mut last_error: Option<WorkflowError> = None;

        for attempt in 1..=max_attempts {
            if request.cancel_token.is_cancelled() {
                return Err(BudgetError::Cancelled {
                    reason: format!(
                        "node `{}` cancelled before retry attempt {attempt}",
                        request.node_id
                    ),
                }
                .into());
            }

            let mut attempt_req = request.clone();
            attempt_req.attempt = attempt;
            let per_attempt_limit = match (
                self.retry_policy.per_attempt_timeout,
                request.effective_timeout,
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, other) => other,
            };
            attempt_req.effective_timeout = per_attempt_limit;

            let attempt_res = match per_attempt_limit {
                Some(limit) => {
                    match tokio::time::timeout(limit, self.primary.execute(attempt_req)).await {
                        Ok(res) => res,
                        Err(_) => Err(BudgetError::node_timeout(
                            request.node_id.as_str(),
                            step_u64,
                            limit,
                        )
                        .into()),
                    }
                }
                None => self.primary.execute(attempt_req).await,
            };

            match attempt_res {
                Ok(mut out) => {
                    if let Some(cb) = &self.circuit_breaker {
                        cb.record_success();
                    }
                    if attempt > 1 {
                        out.artifacts
                            .insert("retry_attempts_used".to_owned(), serde_json::json!(attempt));
                    }
                    return Ok(out);
                }
                Err(err) => {
                    let can_retry = attempt < max_attempts && self.retry_policy.is_eligible(&err);
                    last_error = Some(err);
                    if !can_retry {
                        break;
                    }
                    let backoff_delay = self.retry_policy.backoff.compute_delay(step_u64, attempt);
                    tokio::select! {
                        biased;
                        () = request.cancel_token.cancelled() => {
                            return Err(BudgetError::Cancelled {
                                reason: format!("node `{}` cancelled during retry backoff", request.node_id),
                            }.into());
                        }
                        () = tokio::time::sleep(backoff_delay) => {}
                    }
                }
            }
        }

        let terminal_err = last_error.unwrap_or_else(|| {
            WorkflowError::node_failed(
                request.node_id.as_str(),
                step_u64,
                false,
                "resilient node exhausted attempts",
            )
        });

        if let Some(cb) = &self.circuit_breaker {
            cb.record_failure(terminal_err.to_string());
        }

        self.handle_terminal_failure(request, max_attempts, terminal_err)
            .await
    }
}

impl<S: TypedState> StateGraph<S> {
    /// Registers a `ResilientNode` (wrapped with retry, circuit-breaker, fallback, and DLQ policies).
    pub fn add_resilient_node(
        &mut self,
        node_id: impl Into<String>,
        metadata: NodeMetadata,
        resilient: ResilientNode,
    ) -> WorkflowResult<&mut Self> {
        self.add_handler_node(node_id, metadata, Arc::new(resilient))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::dead_letter::InMemoryDeadLetterStore;
    use crate::workflow_graph::registry::TypedClosureNode;
    use crate::workflow_graph::types::RunStatus;
    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicU32, Ordering};

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct ApiCallState {
        response: String,
    }

    #[tokio::test]
    async fn resilient_node_retries_transient_errors_trips_circuit_breaker_and_uses_fallback_plus_dlq() {
        // 1. Flaky handler succeeds on 3rd attempt
        let calls = Arc::new(AtomicU32::new(0));
        let calls_c = calls.clone();
        let flaky = Arc::new(TypedClosureNode::new(
            move |mut st: ApiCallState, req: NodeExecutionRequest| {
                let c = calls_c.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                    if n < 3 {
                        return Err(WorkflowError::node_failed(
                            req.node_id.as_str(),
                            req.superstep.as_u64(),
                            true,
                            format!("503 transient #{n}"),
                        ));
                    }
                    st.response = format!("ok_on_attempt_{n}");
                    Ok(st)
                }
            },
        ));

        let resilient_ok = ResilientNode::new(flaky).with_retry_policy(
            NodeRetryPolicy::default()
                .with_max_attempts(3)
                .with_backoff(BackoffSchedule::Constant {
                    delay: Duration::from_millis(2),
                }),
        );

        let mut g1 = StateGraph::<ApiCallState>::new("retry_recovery").unwrap();
        g1.add_resilient_node("call_api", NodeMetadata::default(), resilient_ok)
            .unwrap()
            .add_entry_edge("call_api")
            .unwrap()
            .add_finish_edge("call_api")
            .unwrap();
        let rep1 = g1.compile().unwrap().run(ApiCallState::default()).await.unwrap();
        assert_eq!(rep1.final_state.response, "ok_on_attempt_3");

        // 2. Always-failing handler trips circuit breaker, records to DLQ, and serves fallback!
        let dlq = Arc::new(InMemoryDeadLetterStore::new());
        let breaker = NodeCircuitBreaker::new(CircuitBreakerPolicy {
            consecutive_failure_threshold: 1,
            open_cooldown: Duration::from_secs(30),
            half_open_required_successes: 1,
        });
        let broken = Arc::new(TypedClosureNode::new(
            |_st: ApiCallState, req: NodeExecutionRequest| async move {
                Err(WorkflowError::node_failed(
                    req.node_id.as_str(),
                    req.superstep.as_u64(),
                    true,
                    "upstream hard outage",
                ))
            },
        ));
        let resilient_fb = ResilientNode::new(broken)
            .with_retry_policy(
                NodeRetryPolicy::default()
                    .with_max_attempts(2)
                    .with_backoff(BackoffSchedule::Constant {
                        delay: Duration::from_millis(1),
                    }),
            )
            .with_circuit_breaker(breaker.clone())
            .with_dead_letter_queue(dlq.clone())
            .with_fallback(FallbackAction::StaticPatch(
                StatePatch::new()
                    .set("response", "degraded_cached_answer")
                    .unwrap(),
            ));

        let mut g2 = StateGraph::<ApiCallState>::new("cb_fallback").unwrap();
        g2.add_resilient_node("unstable_llm", NodeMetadata::default(), resilient_fb)
            .unwrap()
            .add_entry_edge("unstable_llm")
            .unwrap()
            .add_finish_edge("unstable_llm")
            .unwrap();
        let compiled2 = g2.compile().unwrap();

        let rep2 = compiled2.run(ApiCallState::default()).await.unwrap();
        assert_eq!(rep2.status, RunStatus::Completed);
        assert_eq!(rep2.final_state.response, "degraded_cached_answer");
        assert!(matches!(breaker.status(), CircuitBreakerStatus::Open { .. }));
        assert_eq!(dlq.count_quarantined().unwrap(), 1);
    }
}
