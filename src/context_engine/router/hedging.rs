//! Speculative Hedged Requests Coordinator ("The Tail at Scale").
//!
//! Mitigates P95/P99 tail-latency spikes on interactive turns: dispatches the primary endpoint
//! immediately, waits up to `hedge_delay_ms` (derived dynamically from the primary endpoint's
//! empirical P95 TTFT), and if no response has arrived AND the sliding hedge-rate token bucket
//! permits, fires a concurrent speculative backup request to a fault-isolated secondary endpoint,
//! cancelling the losing leg the instant the first valid response wins.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::catalog::ModelEndpoint;
use super::classifier::LatencySensitivity;
use super::failover::{UpstreamFailureKind, are_fault_isolated};
use super::scoring::ScoredCandidate;

/// Policy governing speculative hedged execution and anti-storm budget throttling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgingConfig {
    /// Master switch enabling speculative hedged backup requests.
    pub enabled: bool,
    /// Minimum latency sensitivity required before hedging is considered (`InteractiveChat` or stricter).
    pub max_eligible_sensitivity: LatencySensitivity,
    /// Floor delay in milliseconds before firing the secondary backup leg.
    pub min_hedge_delay_ms: u64,
    /// Ceiling delay in milliseconds before firing the secondary backup leg.
    pub max_hedge_delay_ms: u64,
    /// Maximum fraction `(0.0, 0.50]` of routed requests allowed to spawn a speculative hedge leg.
    pub max_hedge_rate_ratio: f64,
    /// Require the secondary hedge endpoint to belong to a distinct [`crate::context_engine::types::ProviderFamily`].
    pub require_cross_provider_secondary: bool,
}

impl Default for HedgingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_eligible_sensitivity: LatencySensitivity::InteractiveChat,
            min_hedge_delay_ms: 180,
            max_hedge_delay_ms: 2_200,
            max_hedge_rate_ratio: 0.15,
            require_cross_provider_secondary: true,
        }
    }
}

/// Which leg delivered the winning completion in a hedged execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HedgeWinner {
    PrimaryBeforeHedgeDelay,
    PrimaryAfterHedgeSpawned,
    SecondaryBackupLeg,
}

/// Pre-flight hedging plan attached to a routing decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgeTriggerPlan {
    pub primary: ModelEndpoint,
    pub secondary: ModelEndpoint,
    pub hedge_delay_ms: u64,
}

/// Generic inference response returned by a [`RoutedInferenceBackend`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutedBackendResponse {
    pub content: String,
    pub ttft_ms: f64,
    pub output_tokens: usize,
}

/// Outcome of executing a request through [`HedgedRequestCoordinator`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgeExecutionOutcome {
    pub winning_endpoint: ModelEndpoint,
    pub winner_leg: HedgeWinner,
    pub hedge_was_spawned: bool,
    pub wall_elapsed_ms: f64,
    pub response: RoutedBackendResponse,
}

/// Pluggable async inference backend trait invoked by [`HedgedRequestCoordinator`] and router failover.
#[async_trait]
pub trait RoutedInferenceBackend: Send + Sync {
    /// Dispatches a single model request to `endpoint`. Dropping the returned future cancels the in-flight leg.
    async fn invoke_endpoint(
        &self,
        endpoint: &ModelEndpoint,
        request_payload: &serde_json::Value,
    ) -> std::result::Result<RoutedBackendResponse, UpstreamFailureKind>;
}

/// Stateful coordinator managing speculative hedge triggers and anti-storm budget credits.
#[derive(Debug, Clone)]
pub struct HedgedRequestCoordinator {
    config: HedgingConfig,
    hedge_credits: f64,
    max_credit_burst: f64,
    total_requests_observed: u64,
    total_hedges_spawned: u64,
    total_secondary_wins: u64,
}

impl Default for HedgedRequestCoordinator {
    fn default() -> Self {
        Self::new(HedgingConfig::default())
    }
}

impl HedgedRequestCoordinator {
    /// Initializes a coordinator with an initial burst allowance of 2 speculative hedges.
    pub fn new(config: HedgingConfig) -> Self {
        Self {
            config,
            hedge_credits: 2.0,
            max_credit_burst: 5.0,
            total_requests_observed: 0,
            total_hedges_spawned: 0,
            total_secondary_wins: 0,
        }
    }

    /// Total number of backup hedge legs spawned across this coordinator's lifetime.
    pub const fn total_hedges_spawned(&self) -> u64 {
        self.total_hedges_spawned
    }

    /// Total number of hedged executions won by the speculative secondary endpoint.
    pub const fn total_secondary_wins(&self) -> u64 {
        self.total_secondary_wins
    }

    /// Evaluates whether a routed turn qualifies for speculative hedging and computes [`HedgeTriggerPlan`].
    pub fn plan_hedge(
        &self,
        ranked_candidates: &[ScoredCandidate],
        latency_sensitivity: LatencySensitivity,
    ) -> Option<HedgeTriggerPlan> {
        if !self.config.enabled || ranked_candidates.len() < 2 {
            return None;
        }
        if latency_sensitivity > self.config.max_eligible_sensitivity {
            return None;
        }
        if self.hedge_credits < 1.0 {
            return None;
        }

        let primary = &ranked_candidates[0];
        let secondary = ranked_candidates[1..].iter().find(|cand| {
            !self.config.require_cross_provider_secondary
                || are_fault_isolated(primary.endpoint.provider, cand.endpoint.provider)
        })?;

        let raw_delay = primary.health.p95_ttft_ms.round() as u64;
        let hedge_delay_ms = raw_delay.clamp(
            self.config.min_hedge_delay_ms,
            self.config.max_hedge_delay_ms,
        );

        Some(HedgeTriggerPlan {
            primary: primary.endpoint.clone(),
            secondary: secondary.endpoint.clone(),
            hedge_delay_ms,
        })
    }

    /// Executes `primary` and (if `hedge_plan` is present and `hedge_delay_ms` elapses before
    /// `primary` finishes) races `secondary` via `tokio::select!`, dropping the losing future
    /// immediately to cancel excess token generation.
    pub async fn execute<B: RoutedInferenceBackend + ?Sized>(
        &mut self,
        backend: &B,
        primary: &ModelEndpoint,
        hedge_plan: Option<&HedgeTriggerPlan>,
        payload: &serde_json::Value,
    ) -> std::result::Result<HedgeExecutionOutcome, UpstreamFailureKind> {
        self.total_requests_observed += 1;
        self.hedge_credits =
            (self.hedge_credits + self.config.max_hedge_rate_ratio).min(self.max_credit_burst);

        let started = Instant::now();

        let Some(plan) = hedge_plan.filter(|_| self.hedge_credits >= 1.0) else {
            let resp = backend.invoke_endpoint(primary, payload).await?;
            return Ok(HedgeExecutionOutcome {
                winning_endpoint: primary.clone(),
                winner_leg: HedgeWinner::PrimaryBeforeHedgeDelay,
                hedge_was_spawned: false,
                wall_elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                response: resp,
            });
        };

        let delay = Duration::from_millis(plan.hedge_delay_ms);
        let primary_fut = backend.invoke_endpoint(primary, payload);
        tokio::pin!(primary_fut);

        // Phase 1: Wait up to `hedge_delay_ms` for primary alone.
        tokio::select! {
            biased;
            primary_res = &mut primary_fut => {
                match primary_res {
                    Ok(resp) => {
                        return Ok(HedgeExecutionOutcome {
                            winning_endpoint: primary.clone(),
                            winner_leg: HedgeWinner::PrimaryBeforeHedgeDelay,
                            hedge_was_spawned: false,
                            wall_elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                            response: resp,
                        });
                    }
                    Err(err) if err.is_recoverable() => {
                        // Primary failed fast before hedge timer! Immediately launch secondary backup.
                        self.consume_hedge_credit();
                        let sec_resp = backend.invoke_endpoint(&plan.secondary, payload).await?;
                        self.total_secondary_wins += 1;
                        return Ok(HedgeExecutionOutcome {
                            winning_endpoint: plan.secondary.clone(),
                            winner_leg: HedgeWinner::SecondaryBackupLeg,
                            hedge_was_spawned: true,
                            wall_elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                            response: sec_resp,
                        });
                    }
                    Err(fatal) => return Err(fatal),
                }
            }
            () = tokio::time::sleep(delay) => {}
        }

        // Phase 2: Hedge timer fired while primary is still pending -> race both legs!
        self.consume_hedge_credit();
        let secondary_fut = backend.invoke_endpoint(&plan.secondary, payload);
        tokio::pin!(secondary_fut);

        tokio::select! {
            p_res = &mut primary_fut => {
                match p_res {
                    Ok(resp) => Ok(HedgeExecutionOutcome {
                        winning_endpoint: primary.clone(),
                        winner_leg: HedgeWinner::PrimaryAfterHedgeSpawned,
                        hedge_was_spawned: true,
                        wall_elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                        response: resp,
                    }),
                    Err(_) => {
                        let sec_resp = secondary_fut.await?;
                        self.total_secondary_wins += 1;
                        Ok(HedgeExecutionOutcome {
                            winning_endpoint: plan.secondary.clone(),
                            winner_leg: HedgeWinner::SecondaryBackupLeg,
                            hedge_was_spawned: true,
                            wall_elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                            response: sec_resp,
                        })
                    }
                }
            }
            s_res = &mut secondary_fut => {
                match s_res {
                    Ok(resp) => {
                        self.total_secondary_wins += 1;
                        Ok(HedgeExecutionOutcome {
                            winning_endpoint: plan.secondary.clone(),
                            winner_leg: HedgeWinner::SecondaryBackupLeg,
                            hedge_was_spawned: true,
                            wall_elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                            response: resp,
                        })
                    }
                    Err(_) => {
                        let p_resp = primary_fut.await?;
                        Ok(HedgeExecutionOutcome {
                            winning_endpoint: primary.clone(),
                            winner_leg: HedgeWinner::PrimaryAfterHedgeSpawned,
                            hedge_was_spawned: true,
                            wall_elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
                            response: p_resp,
                        })
                    }
                }
            }
        }
    }

    fn consume_hedge_credit(&mut self) {
        self.hedge_credits = (self.hedge_credits - 1.0).max(0.0);
        self.total_hedges_spawned += 1;
    }
}
