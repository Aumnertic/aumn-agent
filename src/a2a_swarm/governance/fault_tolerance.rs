//! Swarm Fault Tolerance — Hayashibara Phi-Accrual Heartbeat Failure Detector, Per-Capability
//! Concurrency Bulkheads (`BulkheadRegistry`), and Tail-at-Scale Speculative Hedged Execution
//! (`SpeculativeHedger`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::topology::{
    AgentId, SwarmAgent, SwarmTurnInput, SwarmTurnOutput,
};

/// Hayashibara et al. (Cassandra / Akka style) Phi-Accrual Failure Detector tracking heartbeat
/// inter-arrival intervals per peer agent and outputting a continuous suspicion level `phi(now_ms)`.
///
/// A suspicion score `phi >= threshold` (e.g., `8.0`) indicates high statistical certainty that
/// the remote peer has stalled or crashed under its empirical network jitter distribution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhiAccrualDetector {
    /// Suspicion threshold above which an agent is declared unreachable (default: `8.0`).
    pub suspicion_threshold: f64,
    /// Maximum inter-arrival samples retained per agent.
    pub window_size: usize,
    /// Minimum standard deviation floor (ms) preventing hair-trigger false positives on zero-jitter links.
    pub min_std_dev_ms: f64,
    /// Bootstrap expected heartbeat interval (ms) used when only a single heartbeat has been seen.
    pub initial_interval_ms: f64,
    peers: BTreeMap<AgentId, HeartbeatHistory>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HeartbeatHistory {
    last_heartbeat_ms: i64,
    intervals_ms: VecDeque<f64>,
}

impl Default for PhiAccrualDetector {
    fn default() -> Self {
        Self::new(8.0, 500.0)
    }
}

impl PhiAccrualDetector {
    /// Creates a new [`PhiAccrualDetector`] with `suspicion_threshold` and `initial_interval_ms`.
    pub fn new(suspicion_threshold: f64, initial_interval_ms: f64) -> Self {
        Self {
            suspicion_threshold: suspicion_threshold.max(1.0),
            window_size: 64,
            min_std_dev_ms: 50.0,
            initial_interval_ms: initial_interval_ms.max(10.0),
            peers: BTreeMap::new(),
        }
    }

    /// Records a heartbeat arrival from `agent_id` at `now_ms`.
    pub fn record_heartbeat(&mut self, agent_id: impl Into<String>, now_ms: i64) {
        let id = agent_id.into();
        match self.peers.get_mut(&id) {
            None => {
                let mut intervals = VecDeque::with_capacity(self.window_size);
                intervals.push_back(self.initial_interval_ms);
                self.peers.insert(
                    id,
                    HeartbeatHistory {
                        last_heartbeat_ms: now_ms,
                        intervals_ms: intervals,
                    },
                );
            }
            Some(hist) => {
                if now_ms > hist.last_heartbeat_ms {
                    let delta = (now_ms - hist.last_heartbeat_ms) as f64;
                    while hist.intervals_ms.len() >= self.window_size.max(4) {
                        hist.intervals_ms.pop_front();
                    }
                    hist.intervals_ms.push_back(delta);
                    hist.last_heartbeat_ms = now_ms;
                }
            }
        }
    }

    /// Computes the continuous suspicion score `phi(now_ms) = -log10(1 - F(t_since_last))` under
    /// a Gaussian inter-arrival model `N(mean, std_dev^2)` using Akka's logistic normal CDF
    /// approximation. Returns `None` if `agent_id` has never registered a heartbeat.
    pub fn phi_at(&self, agent_id: &str, now_ms: i64) -> Option<f64> {
        let hist = self.peers.get(agent_id)?;
        let elapsed = (now_ms - hist.last_heartbeat_ms).max(0) as f64;
        let n = hist.intervals_ms.len().max(1) as f64;
        let mean: f64 = hist.intervals_ms.iter().sum::<f64>() / n;
        let var: f64 = hist
            .intervals_ms
            .iter()
            .map(|&x| (x - mean) * (x - mean))
            .sum::<f64>()
            / n;
        let std_dev = var.sqrt().max(self.min_std_dev_ms);

        let y = (elapsed - mean) / std_dev;
        let e = (-y * (1.5976 + 0.070566 * y * y)).exp();
        let p_later = if elapsed > mean {
            e / (1.0 + e)
        } else {
            1.0 - 1.0 / (1.0 + e)
        };
        let phi = (-p_later.max(1e-30).log10()).max(0.0);
        Some(phi)
    }

    /// Returns `true` if `agent_id` is known and its `phi_at(now_ms) < suspicion_threshold`.
    pub fn is_alive(&self, agent_id: &str, now_ms: i64) -> bool {
        self.phi_at(agent_id, now_ms)
            .is_some_and(|phi| phi < self.suspicion_threshold)
    }

    /// Lists all registered agents whose suspicion score meets or exceeds `suspicion_threshold`.
    pub fn suspected_failed_agents(&self, now_ms: i64) -> Vec<(AgentId, f64)> {
        self.peers
            .keys()
            .filter_map(|id| {
                let phi = self.phi_at(id, now_ms)?;
                (phi >= self.suspicion_threshold).then(|| (id.clone(), phi))
            })
            .collect()
    }
}

/// Resource isolation bulkhead partition limiting concurrent in-flight executions per capability
/// lane so a slow or wedged tool/agent class cannot exhaust swarm worker threads.
#[derive(Debug, Clone)]
pub struct BulkheadRegistry {
    lanes: BTreeMap<String, BulkheadLane>,
}

#[derive(Debug, Clone)]
struct BulkheadLane {
    max_concurrent: usize,
    acquire_timeout: Duration,
    semaphore: Arc<Semaphore>,
}

/// RAII permit releasing a bulkhead slot automatically on drop.
#[derive(Debug)]
pub struct BulkheadPermit {
    lane_name: String,
    _permit: OwnedSemaphorePermit,
}

impl BulkheadPermit {
    /// Name of the bulkhead lane holding this permit.
    pub fn lane_name(&self) -> &str {
        &self.lane_name
    }
}

impl Default for BulkheadRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkheadRegistry {
    /// Creates an empty [`BulkheadRegistry`].
    pub fn new() -> Self {
        Self {
            lanes: BTreeMap::new(),
        }
    }

    /// Configures a named isolation lane allowing at most `max_concurrent` simultaneous executions
    /// and waiting at most `acquire_timeout` before failing fast with [`A2aError::RateLimitExceeded`].
    pub fn configure_lane(
        &mut self,
        lane_name: impl Into<String>,
        max_concurrent: usize,
        acquire_timeout: Duration,
    ) {
        let cap = max_concurrent.max(1);
        self.lanes.insert(
            lane_name.into(),
            BulkheadLane {
                max_concurrent: cap,
                acquire_timeout,
                semaphore: Arc::new(Semaphore::new(cap)),
            },
        );
    }

    /// Available permits currently free in `lane_name`.
    pub fn available_permits(&self, lane_name: &str) -> Option<usize> {
        self.lanes
            .get(lane_name)
            .map(|l| l.semaphore.available_permits())
    }

    /// Configured concurrency cap for `lane_name`.
    pub fn lane_capacity(&self, lane_name: &str) -> Option<usize> {
        self.lanes.get(lane_name).map(|l| l.max_concurrent)
    }

    /// Acquires a permit for `lane_name`, failing fast if `acquire_timeout` elapses.
    pub async fn acquire(&self, lane_name: &str) -> A2aResult<BulkheadPermit> {
        let lane = self.lanes.get(lane_name).ok_or_else(|| {
            A2aError::Governance(format!("unconfigured bulkhead lane `{lane_name}`"))
        })?;
        let sem = Arc::clone(&lane.semaphore);
        match tokio::time::timeout(lane.acquire_timeout, sem.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(BulkheadPermit {
                lane_name: lane_name.to_owned(),
                _permit: permit,
            }),
            Ok(Err(_closed)) => Err(A2aError::Governance(format!(
                "bulkhead lane `{lane_name}` semaphore closed"
            ))),
            Err(_elapsed) => Err(A2aError::RateLimitExceeded {
                reason: format!(
                    "bulkhead lane `{lane_name}` saturated (max_concurrent={})",
                    lane.max_concurrent
                ),
                retry_after_ms: Some(u64::try_from(lane.acquire_timeout.as_millis()).unwrap_or(100)),
            }),
        }
    }
}

/// Outcome metadata returned by [`SpeculativeHedger::execute_hedged`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HedgedExecutionOutcome {
    /// Winning [`SwarmTurnOutput`] from whichever agent completed first without error.
    pub output: SwarmTurnOutput,
    /// `true` if the backup hedge agent was spawned because the primary exceeded `hedge_delay`.
    pub hedge_triggered: bool,
    /// `true` if the backup hedge agent delivered the winning response before the primary.
    pub fulfilled_by_backup: bool,
}

/// Dean & Barroso ("The Tail at Scale") speculative hedged execution coordinator: dispatches
/// `primary` immediately, only spawns `backup` if `hedge_delay` elapses without completion, and
/// returns the first successful response while canceling the slower leg.
#[derive(Debug, Clone)]
pub struct SpeculativeHedger {
    hedge_delay: Duration,
    hard_timeout: Duration,
}

impl SpeculativeHedger {
    /// Creates a new [`SpeculativeHedger`].
    pub fn new(hedge_delay: Duration, hard_timeout: Duration) -> Self {
        Self {
            hedge_delay,
            hard_timeout: hard_timeout.max(hedge_delay),
        }
    }

    /// Executes `input` against `primary`, speculatively launching `backup` after `hedge_delay`
    /// if `primary` is still in flight or fails immediately.
    pub async fn execute_hedged(
        &self,
        primary: Arc<dyn SwarmAgent>,
        backup: Arc<dyn SwarmAgent>,
        input: SwarmTurnInput,
    ) -> A2aResult<HedgedExecutionOutcome> {
        let backup_input = input.clone();
        let mut primary_handle = tokio::spawn(async move { primary.execute_turn(input).await });

        // Fast path: wait up to `hedge_delay` for `primary` alone so 95% of fast calls pay zero overhead!
        tokio::select! {
            primary_res = &mut primary_handle => {
                match primary_res {
                    Ok(Ok(out)) => {
                        return Ok(HedgedExecutionOutcome {
                            output: out,
                            hedge_triggered: false,
                            fulfilled_by_backup: false,
                        });
                    }
                    Ok(Err(_primary_err)) => {
                        // Primary failed fast -> fall through immediately to launch backup!
                    }
                    Err(_join_err) => {}
                }
            }
            () = tokio::time::sleep(self.hedge_delay) => {
                // Primary exceeded hedge_delay -> spawn speculative backup while keeping primary alive!
            }
        }

        let remaining = self.hard_timeout.saturating_sub(self.hedge_delay).max(Duration::from_millis(20));
        let mut backup_handle =
            tokio::spawn(async move { backup.execute_turn(backup_input).await });
        let primary_abort = primary_handle.abort_handle();
        let backup_abort = backup_handle.abort_handle();

        let hedged_race = tokio::time::timeout(remaining, async {
            if primary_handle.is_finished() {
                let b_out = backup_handle
                    .await
                    .map_err(|e| A2aError::Governance(format!("backup hedge panicked: {e}")))??;
                return Ok::<_, A2aError>(HedgedExecutionOutcome {
                    output: b_out,
                    hedge_triggered: true,
                    fulfilled_by_backup: true,
                });
            }

            tokio::select! {
                p_res = &mut primary_handle => {
                    match p_res {
                        Ok(Ok(p_out)) => {
                            backup_handle.abort();
                            Ok(HedgedExecutionOutcome {
                                output: p_out,
                                hedge_triggered: true,
                                fulfilled_by_backup: false,
                            })
                        }
                        _ => {
                            let b_out = backup_handle
                                .await
                                .map_err(|e| A2aError::Governance(format!("backup hedge panicked: {e}")))??;
                            Ok(HedgedExecutionOutcome {
                                output: b_out,
                                hedge_triggered: true,
                                fulfilled_by_backup: true,
                            })
                        }
                    }
                }
                b_res = &mut backup_handle => {
                    match b_res {
                        Ok(Ok(b_out)) => {
                            primary_handle.abort();
                            Ok(HedgedExecutionOutcome {
                                output: b_out,
                                hedge_triggered: true,
                                fulfilled_by_backup: true,
                            })
                        }
                        _ => {
                            let p_out = primary_handle
                                .await
                                .map_err(|e| A2aError::Governance(format!("primary task panicked: {e}")))??;
                            Ok(HedgedExecutionOutcome {
                                output: p_out,
                                hedge_triggered: true,
                                fulfilled_by_backup: false,
                            })
                        }
                    }
                }
            }
        })
        .await;

        match hedged_race {
            Ok(res) => res,
            Err(_timeout) => {
                primary_abort.abort();
                backup_abort.abort();
                Err(A2aError::Governance(format!(
                    "hedged execution timed out after {}ms on both primary and backup",
                    self.hard_timeout.as_millis()
                )))
            }
        }
    }
}
