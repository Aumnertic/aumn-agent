//! RouteLLM / LiteLLM-Style Adaptive Multi-Model Router.
//!
//! Submodules:
//! - [`catalog`]: Multi-provider `Fast`, `Standard`, `Frontier`, and `Reasoning` model capabilities & pricing.
//! - [`classifier`]: Logistic win-rate query complexity, modality, tool-depth, and latency classifier.
//! - [`health`]: Continuous half-life EWMA TTFT/latency/error tracker with 3-state circuit breakers.
//! - [`scoring`]: Pareto candidate utility scorer incorporating session KV-cache prefix affinity.
//! - [`thinking_budget`]: Adaptive `reasoning_effort` / `thinking_tokens` controller with retry step-up.
//! - [`failover`]: Cross-provider fault-isolated failover chains and cascade tier escalation.
//! - [`hedging`]: Speculative hedged backup requests (`tokio::select!`) bounded by anti-storm credits.
//! - [`telemetry`]: Spend ledger and offline counterfactual threshold replay simulator.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_engine::types::{ContextMessage, ToolSchemaSpec};
use crate::context_engine::{ContextEngineError, Result};

pub mod catalog;
pub mod classifier;
pub mod failover;
pub mod health;
pub mod hedging;
pub mod scoring;
pub mod telemetry;
pub mod thinking_budget;

pub use catalog::{
    Modality, ModelCapabilities, ModelCatalog, ModelEndpoint, ModelPricing, ModelTier,
};
pub use classifier::{
    ClassificationInput, ClassifierWeights, FeatureContribution, LatencySensitivity,
    QueryClassification, QueryClassifier, ToolDepthHorizon,
};
pub use failover::{
    FailoverChain, FailoverConfig, FailoverDecision, FailoverPlanner, UpstreamFailureKind,
    are_fault_isolated, classify_http_status,
};
pub use health::{
    CallTelemetrySample, CircuitState, EndpointHealthRegistry, EndpointHealthSnapshot,
    HealthTrackerConfig,
};
pub use hedging::{
    HedgeExecutionOutcome, HedgeTriggerPlan, HedgeWinner, HedgedRequestCoordinator, HedgingConfig,
    RoutedBackendResponse, RoutedInferenceBackend,
};
pub use scoring::{
    CandidateScorer, CandidateScoringReport, RejectionReason, RoutingConstraints, ScoredCandidate,
    ScoringWeights, SessionCacheAffinity,
};
pub use telemetry::{
    CounterfactualReplayReport, RoutedTurnRecord, RouterSummarySnapshot, RouterTelemetryLedger,
};
pub use thinking_budget::{
    ReasoningEffortLevel, ThinkingBudgetConfig, ThinkingBudgetController, ThinkingDirective,
};

/// Unified configuration bundle for [`AdaptiveModelRouter`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AdaptiveRouterConfig {
    pub classifier: ClassifierWeights,
    pub scoring: ScoringWeights,
    pub health: HealthTrackerConfig,
    pub thinking: ThinkingBudgetConfig,
    pub failover: FailoverConfig,
    pub hedging: HedgingConfig,
}

/// Turn-level routing query passed to [`AdaptiveModelRouter::route_turn`].
#[derive(Debug, Clone)]
pub struct RoutingRequest<'a> {
    pub messages: &'a [ContextMessage],
    pub tools: &'a [ToolSchemaSpec],
    pub constraints: RoutingConstraints,
    pub unresolved_error_count: usize,
    pub retry_attempt: usize,
    pub requires_strict_json_schema: bool,
    pub now_unix_ms: u64,
}

/// Complete explainable routing plan returned by [`AdaptiveModelRouter::route_turn`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub primary_endpoint: ModelEndpoint,
    pub classification: QueryClassification,
    pub thinking_directive: ThinkingDirective,
    pub failover_chain: FailoverChain,
    pub hedge_plan: Option<HedgeTriggerPlan>,
    pub scoring_report: CandidateScoringReport,
}

/// End-to-end execution result from [`AdaptiveModelRouter::execute_routed`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutedExecutionResult {
    pub decision: RoutingDecision,
    pub served_by_endpoint: ModelEndpoint,
    pub response: RoutedBackendResponse,
    pub failover_hops_used: usize,
    pub hedge_spawned: bool,
    pub hedge_winner: Option<HedgeWinner>,
    pub total_wall_ms: f64,
    pub spend_record: Option<RoutedTurnRecord>,
}

/// Stateful adaptive multi-model router integrating classification, EWMA health, cache-affinity
/// scoring, thinking budgets, cross-provider failover, speculative hedging, and spend telemetry.
#[derive(Debug, Clone)]
pub struct AdaptiveModelRouter {
    catalog: ModelCatalog,
    classifier: QueryClassifier,
    scorer: CandidateScorer,
    health: EndpointHealthRegistry,
    thinking: ThinkingBudgetController,
    failover: FailoverPlanner,
    hedger: HedgedRequestCoordinator,
    telemetry: RouterTelemetryLedger,
}

impl Default for AdaptiveModelRouter {
    fn default() -> Self {
        Self::new(
            ModelCatalog::default_production_catalog(),
            AdaptiveRouterConfig::default(),
        )
    }
}

impl AdaptiveModelRouter {
    /// Constructs a new [`AdaptiveModelRouter`] over `catalog` and `config`.
    pub fn new(catalog: ModelCatalog, config: AdaptiveRouterConfig) -> Self {
        Self {
            catalog,
            classifier: QueryClassifier::new(config.classifier),
            scorer: CandidateScorer::new(config.scoring),
            health: EndpointHealthRegistry::new(config.health),
            thinking: ThinkingBudgetController::new(config.thinking),
            failover: FailoverPlanner::new(config.failover),
            hedger: HedgedRequestCoordinator::new(config.hedging),
            telemetry: RouterTelemetryLedger::default(),
        }
    }

    /// Borrows the active [`ModelCatalog`].
    pub const fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// Mutably borrows the [`ModelCatalog`] to register or toggle endpoints dynamically.
    pub fn catalog_mut(&mut self) -> &mut ModelCatalog {
        &mut self.catalog
    }

    /// Borrows the [`EndpointHealthRegistry`].
    pub const fn health_registry(&self) -> &EndpointHealthRegistry {
        &self.health
    }

    /// Mutably borrows the [`EndpointHealthRegistry`].
    pub fn health_registry_mut(&mut self) -> &mut EndpointHealthRegistry {
        &mut self.health
    }

    /// Borrows the [`RouterTelemetryLedger`].
    pub const fn telemetry(&self) -> &RouterTelemetryLedger {
        &self.telemetry
    }

    /// Computes an explainable [`RoutingDecision`] without dispatching network I/O.
    pub fn route_turn(&mut self, req: &RoutingRequest<'_>) -> Result<RoutingDecision> {
        let classification = self.classifier.classify(&ClassificationInput {
            messages: req.messages,
            tools: req.tools,
            estimated_prompt_tokens: req.constraints.required_prompt_tokens,
            unresolved_error_count: req.unresolved_error_count,
            consecutive_retry_count: req.retry_attempt,
            requires_strict_json_schema: req.requires_strict_json_schema,
            latency_sensitivity: req.constraints.latency_sensitivity,
        });

        let scoring_report = self.scorer.score_candidates(
            &self.catalog,
            &mut self.health,
            &classification,
            &req.constraints,
            req.now_unix_ms,
        );

        let failover_chain = self
            .failover
            .build_chain(&scoring_report.ranked)
            .ok_or_else(|| ContextEngineError::IntegrityViolation {
                details: format!(
                    "no admissible model endpoint satisfied routing constraints ({} rejected)",
                    scoring_report.rejected.len()
                ),
            })?;

        let primary_endpoint = failover_chain.primary.endpoint.clone();
        let thinking_directive = self.thinking.compute_directive(
            &primary_endpoint,
            &classification,
            req.retry_attempt,
            req.constraints.required_prompt_tokens,
            req.constraints.expected_output_tokens,
            req.constraints.latency_sensitivity,
        );
        let hedge_plan = self
            .hedger
            .plan_hedge(&scoring_report.ranked, req.constraints.latency_sensitivity);

        Ok(RoutingDecision {
            primary_endpoint,
            classification,
            thinking_directive,
            failover_chain,
            hedge_plan,
            scoring_report,
        })
    }

    /// Routes `req` and executes it against `backend` with speculative hedging on the primary
    /// attempt and automatic cross-provider failover / cascade tier escalation on failure.
    pub async fn execute_routed<B: RoutedInferenceBackend + ?Sized>(
        &mut self,
        req: &RoutingRequest<'_>,
        payload: &Value,
        backend: &B,
    ) -> Result<RoutedExecutionResult> {
        let decision = self.route_turn(req)?;
        let mut current_ep = decision.primary_endpoint.clone();
        let mut tried_ids = vec![current_ep.endpoint_id.clone()];
        let mut attempt = 1_usize;
        let mut failover_hops_used = 0_usize;
        let mut cumulative_wall_ms = 0.0_f64;

        loop {
            let active_hedge = if attempt == 1 {
                decision.hedge_plan.as_ref()
            } else {
                None
            };

            match self
                .hedger
                .execute(backend, &current_ep, active_hedge, payload)
                .await
            {
                Ok(outcome) => {
                    cumulative_wall_ms += outcome.wall_elapsed_ms;
                    let winner = &outcome.winning_endpoint;
                    self.health.record_sample(
                        &winner.endpoint_id,
                        winner.capabilities.baseline_ttft_ms,
                        winner.capabilities.baseline_tokens_per_sec,
                        &CallTelemetrySample {
                            timestamp_ms: req.now_unix_ms,
                            succeeded: true,
                            is_rate_limit_429: false,
                            is_timeout: false,
                            ttft_ms: Some(outcome.response.ttft_ms),
                            total_latency_ms: outcome.wall_elapsed_ms,
                            output_tokens: outcome.response.output_tokens,
                            retry_after_ms: None,
                            error_label: None,
                        },
                    );

                    let warm_cached = if req.constraints.cache_affinity.warm_provider
                        == Some(winner.provider)
                        && req
                            .constraints
                            .cache_affinity
                            .warm_model_id
                            .as_deref()
                            .is_some_and(|m| m == winner.model_id)
                    {
                        req.constraints
                            .cache_affinity
                            .warm_prefix_tokens
                            .min(req.constraints.required_prompt_tokens)
                    } else {
                        0
                    };

                    let spend_record = self.telemetry.record_turn(
                        &self.catalog,
                        &winner.endpoint_id,
                        decision.classification.strong_model_win_probability,
                        req.constraints.required_prompt_tokens,
                        warm_cached,
                        outcome.response.output_tokens,
                        decision.thinking_directive.thinking_budget_tokens,
                        cumulative_wall_ms,
                        failover_hops_used,
                        outcome.hedge_was_spawned,
                    );

                    return Ok(RoutedExecutionResult {
                        decision,
                        served_by_endpoint: outcome.winning_endpoint,
                        response: outcome.response,
                        failover_hops_used,
                        hedge_spawned: outcome.hedge_was_spawned,
                        hedge_winner: Some(outcome.winner_leg),
                        total_wall_ms: cumulative_wall_ms,
                        spend_record,
                    });
                }
                Err(failure) => {
                    let retry_after = match failure {
                        UpstreamFailureKind::Http429RateLimit { retry_after_ms } => retry_after_ms,
                        _ => None,
                    };
                    self.health.record_sample(
                        &current_ep.endpoint_id,
                        current_ep.capabilities.baseline_ttft_ms,
                        current_ep.capabilities.baseline_tokens_per_sec,
                        &CallTelemetrySample {
                            timestamp_ms: req.now_unix_ms,
                            succeeded: false,
                            is_rate_limit_429: matches!(
                                failure,
                                UpstreamFailureKind::Http429RateLimit { .. }
                            ),
                            is_timeout: matches!(
                                failure,
                                UpstreamFailureKind::NetworkOrStreamTimeout
                            ),
                            ttft_ms: None,
                            total_latency_ms: 0.0,
                            output_tokens: 0,
                            retry_after_ms: retry_after,
                            error_label: Some(format!("{failure:?}")),
                        },
                    );

                    match self.failover.select_next_hop(
                        &current_ep,
                        &failure,
                        attempt,
                        &tried_ids,
                        &decision.scoring_report.ranked,
                    ) {
                        FailoverDecision::SwitchEndpoint {
                            next_endpoint,
                            backoff_delay_ms,
                            ..
                        } => {
                            if backoff_delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(backoff_delay_ms)).await;
                                cumulative_wall_ms += backoff_delay_ms as f64;
                            }
                            tried_ids.push(next_endpoint.endpoint_id.clone());
                            current_ep = next_endpoint;
                            attempt += 1;
                            failover_hops_used += 1;
                        }
                        FailoverDecision::Abort { reason } => {
                            return Err(ContextEngineError::IntegrityViolation {
                                details: format!("adaptive router failover exhausted: {reason}"),
                            });
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::context_engine::types::{ContentPart, ImageDetailLevel, ProviderFamily};

    #[test]
    fn classifier_routes_trivial_vs_multimodal_vs_deep_reasoning_and_scales_thinking() {
        let mut router = AdaptiveModelRouter::default();

        // 1. Trivial interactive greeting -> Fast tier, thinking disabled
        let easy_msgs = vec![ContextMessage::user(1, "Say hello in one sentence.")];
        let mut easy_constraints = RoutingConstraints::default();
        easy_constraints.required_prompt_tokens = 200;
        easy_constraints.latency_sensitivity = LatencySensitivity::RealtimeSubSecond;

        let easy_dec = router
            .route_turn(&RoutingRequest {
                messages: &easy_msgs,
                tools: &[],
                constraints: easy_constraints,
                unresolved_error_count: 0,
                retry_attempt: 0,
                requires_strict_json_schema: false,
                now_unix_ms: 1_000_000,
            })
            .expect("easy route");
        assert_eq!(easy_dec.classification.recommended_tier, ModelTier::Fast);
        assert!(!easy_dec.thinking_directive.enabled);

        // 2. Hard formal concurrency & dynamic programming proof with active unresolved errors -> Frontier/Reasoning + Thinking enabled!
        let hard_msgs = vec![ContextMessage::user(
            5,
            "Prove linearizability invariants of this distributed consensus state machine, fix the deadlock race condition, and derive the dynamic programming knapsack complexity:\n```rust\npub async fn commit_superstep() -> Result<()> { todo!() }\n```\n- Step 1: Audit error[E0502]\n- Step 2: Refactor state machine across all modules",
        )];
        let mut hard_constraints = RoutingConstraints::default();
        hard_constraints.required_prompt_tokens = 38_000;
        hard_constraints.latency_sensitivity = LatencySensitivity::DeepBatchBackground;

        let hard_dec_try0 = router
            .route_turn(&RoutingRequest {
                messages: &hard_msgs,
                tools: &[],
                constraints: hard_constraints.clone(),
                unresolved_error_count: 2,
                retry_attempt: 0,
                requires_strict_json_schema: true,
                now_unix_ms: 1_000_500,
            })
            .expect("hard route");
        assert!(hard_dec_try0.classification.recommended_tier >= ModelTier::Frontier);
        assert!(hard_dec_try0.thinking_directive.enabled);
        assert!(hard_dec_try0.thinking_directive.thinking_budget_tokens >= 1_024);

        // Retry step-up boosts thinking budget on retry_attempt = 2!
        let hard_dec_try2 = router
            .route_turn(&RoutingRequest {
                messages: &hard_msgs,
                tools: &[],
                constraints: hard_constraints,
                unresolved_error_count: 2,
                retry_attempt: 2,
                requires_strict_json_schema: true,
                now_unix_ms: 1_001_000,
            })
            .expect("hard retry route");
        assert!(
            hard_dec_try2.thinking_directive.thinking_budget_tokens
                >= hard_dec_try0.thinking_directive.thinking_budget_tokens
        );

        // 3. Vision attachment automatically rejects text-only DeepSeek endpoints!
        let mut img_msg = ContextMessage::user(1, "Describe the diagram in this image");
        img_msg.parts.push(ContentPart::Image {
            media_type: "image/png".to_owned(),
            width: 1024,
            height: 768,
            detail: ImageDetailLevel::High,
            uri_or_hash: "sha256:diagram".to_owned(),
        });
        let img_dec = router
            .route_turn(&RoutingRequest {
                messages: &[img_msg],
                tools: &[],
                constraints: RoutingConstraints::default(),
                unresolved_error_count: 0,
                retry_attempt: 0,
                requires_strict_json_schema: false,
                now_unix_ms: 1_002_000,
            })
            .expect("vision route");
        assert!(img_dec.classification.required_modalities.contains(&Modality::Vision));
        assert_ne!(img_dec.primary_endpoint.provider, ProviderFamily::DeepSeek);
    }

    #[test]
    fn kv_cache_affinity_sticks_to_warm_endpoint_and_circuit_breaker_trips_on_429() {
        let mut router = AdaptiveModelRouter::default();
        let msgs = vec![ContextMessage::user(
            3,
            "Refactor pipeline handler `fn process_turn()` and run verification step-by-step",
        )];

        let mut constraints = RoutingConstraints::default();
        constraints.required_prompt_tokens = 60_000;
        constraints.cache_affinity = SessionCacheAffinity {
            warm_provider: Some(ProviderFamily::Anthropic),
            warm_model_id: Some("claude-sonnet-4-20250514".to_owned()),
            warm_prefix_tokens: 55_000,
        };

        let dec1 = router
            .route_turn(&RoutingRequest {
                messages: &msgs,
                tools: &[],
                constraints: constraints.clone(),
                unresolved_error_count: 0,
                retry_attempt: 0,
                requires_strict_json_schema: false,
                now_unix_ms: 2_000_000,
            })
            .expect("warm route");
        assert_eq!(dec1.primary_endpoint.endpoint_id, "anthropic/claude-sonnet-4");

        // Now record a 429 rate-limit with Retry-After = 30_000ms on anthropic/claude-sonnet-4 -> circuit trips Open!
        router.health_registry_mut().record_sample(
            "anthropic/claude-sonnet-4",
            520.0,
            78.0,
            &CallTelemetrySample {
                timestamp_ms: 2_001_000,
                succeeded: false,
                is_rate_limit_429: true,
                is_timeout: false,
                ttft_ms: None,
                total_latency_ms: 50.0,
                output_tokens: 0,
                retry_after_ms: Some(30_000),
                error_label: Some("429_rate_limit".to_owned()),
            },
        );

        let dec2 = router
            .route_turn(&RoutingRequest {
                messages: &msgs,
                tools: &[],
                constraints,
                unresolved_error_count: 0,
                retry_attempt: 0,
                requires_strict_json_schema: false,
                now_unix_ms: 2_005_000,
            })
            .expect("failover route while circuit open");
        assert_ne!(dec2.primary_endpoint.endpoint_id, "anthropic/claude-sonnet-4");
        assert!(
            dec2.scoring_report
                .rejected
                .iter()
                .any(|(id, r)| id == "anthropic/claude-sonnet-4"
                    && *r == RejectionReason::CircuitBreakerOpen)
        );
    }

    struct MockFailoverAndHedgeBackend {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl RoutedInferenceBackend for MockFailoverAndHedgeBackend {
        async fn invoke_endpoint(
            &self,
            endpoint: &ModelEndpoint,
            _request_payload: &Value,
        ) -> std::result::Result<RoutedBackendResponse, UpstreamFailureKind> {
            self.calls
                .lock()
                .expect("lock")
                .push(endpoint.endpoint_id.clone());

            // Simulate first provider returning 529 Overloaded, second provider succeeding immediately!
            if endpoint.provider == ProviderFamily::Gemini {
                Err(UpstreamFailureKind::Http529Overloaded)
            } else {
                Ok(RoutedBackendResponse {
                    content: format!("handled by {}", endpoint.endpoint_id),
                    ttft_ms: 110.0,
                    output_tokens: 95,
                })
            }
        }
    }

    #[tokio::test]
    async fn execute_routed_recovers_via_cross_provider_failover_and_logs_telemetry() {
        let mut cfg = AdaptiveRouterConfig::default();
        cfg.hedging.enabled = false; // Test deterministic failover chain first
        let mut router = AdaptiveModelRouter::new(ModelCatalog::default_production_catalog(), cfg);

        let msgs = vec![ContextMessage::user(1, "Quick status ping")];
        let mut constraints = RoutingConstraints::default();
        constraints.preferred_provider = Some(ProviderFamily::Gemini);
        constraints.required_prompt_tokens = 2_000;

        let backend = MockFailoverAndHedgeBackend {
            calls: Mutex::new(Vec::new()),
        };

        let res = router
            .execute_routed(
                &RoutingRequest {
                    messages: &msgs,
                    tools: &[],
                    constraints,
                    unresolved_error_count: 0,
                    retry_attempt: 0,
                    requires_strict_json_schema: false,
                    now_unix_ms: 5_000_000,
                },
                &json!({"test": true}),
                &backend,
            )
            .await
            .expect("failover execution must succeed");

        assert_eq!(res.failover_hops_used, 1);
        assert_ne!(res.served_by_endpoint.provider, ProviderFamily::Gemini);
        assert_eq!(router.telemetry().summary().total_turns, 1);
        assert_eq!(router.telemetry().summary().failover_turn_count, 1);

        let replay = router
            .telemetry()
            .replay_threshold_counterfactual(router.catalog(), &ClassifierWeights::default());
        assert_eq!(replay.evaluated_turns, 1);
    }
}
