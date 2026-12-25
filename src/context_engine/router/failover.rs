//! Automatic Cross-Provider Failover & Cascade Tier Escalation Engine.
//!
//! Builds provider-diverse fallback chains from ranked [`ScoredCandidate`] lists so transient
//! provider outages (`429`, `529`, `5xx`, network timeouts) hop immediately (0ms delay) to an
//! independent [`ProviderFamily`], while semantic output failures (`MalformedToolOrSchemaOutput`)
//! trigger automatic **Cascade Tier Escalation** (`Fast -> Standard -> Frontier -> Reasoning`).

use serde::{Deserialize, Serialize};

use crate::context_engine::types::ProviderFamily;

use super::catalog::{ModelEndpoint, ModelTier};
use super::scoring::ScoredCandidate;

/// Normalized classification of an upstream LLM call failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamFailureKind {
    Http429RateLimit { retry_after_ms: Option<u64> },
    Http529Overloaded,
    Http5xxServerError { status: u16 },
    NetworkOrStreamTimeout,
    ContextWindowExceeded,
    MalformedToolOrSchemaOutput,
    ContentPolicyRefusal,
    FatalAuthOrInvalidRequest,
}

impl UpstreamFailureKind {
    /// Whether retrying or failing over to another endpoint can recover from this error.
    pub const fn is_recoverable(&self) -> bool {
        !matches!(self, Self::FatalAuthOrInvalidRequest)
    }

    /// Whether the failure indicates systemic provider pressure favoring a *different* `ProviderFamily`.
    pub const fn prefers_cross_provider_hop(&self) -> bool {
        matches!(
            self,
            Self::Http429RateLimit { .. }
                | Self::Http529Overloaded
                | Self::Http5xxServerError { .. }
                | Self::NetworkOrStreamTimeout
        )
    }

    /// Whether the failure indicates model capability insufficiency requiring tier escalation.
    pub const fn triggers_tier_escalation(&self) -> bool {
        matches!(self, Self::MalformedToolOrSchemaOutput)
    }

    /// Whether failing over to an endpoint with a *larger* `max_context_tokens` can recover.
    pub const fn requires_larger_context_window(&self) -> bool {
        matches!(self, Self::ContextWindowExceeded)
    }
}

/// Configuration for fallback chain construction and retry backoff timing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverConfig {
    /// Maximum total attempts (1 primary + `max_attempts - 1` fallbacks).
    pub max_attempts: usize,
    /// Base backoff delay in milliseconds when retrying within the same provider family.
    pub same_provider_base_backoff_ms: u64,
    /// Maximum backoff cap in milliseconds.
    pub max_backoff_ms: u64,
    /// Prefer placing distinct [`ProviderFamily`] endpoints at the front of the fallback chain.
    pub enforce_provider_diversity: bool,
}

impl Default for FailoverConfig {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            same_provider_base_backoff_ms: 250,
            max_backoff_ms: 3_000,
            enforce_provider_diversity: true,
        }
    }
}

/// Concrete recovery action chosen after an attempt fails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FailoverDecision {
    /// Switch to `next_endpoint` after waiting `backoff_delay_ms` (0ms on cross-provider hop).
    SwitchEndpoint {
        next_endpoint: ModelEndpoint,
        backoff_delay_ms: u64,
        escalated_tier: bool,
        cross_provider_hop: bool,
        reason: String,
    },
    /// Abort routing because error is unrecoverable or fallback chain is exhausted.
    Abort { reason: String },
}

/// Pre-computed ordered primary + fallback plan for a routed request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailoverChain {
    pub primary: ScoredCandidate,
    pub fallbacks: Vec<ScoredCandidate>,
}

/// Planner constructing provider-diverse fallback chains and dynamic error-driven recovery hops.
#[derive(Debug, Clone, Default)]
pub struct FailoverPlanner {
    config: FailoverConfig,
}

impl FailoverPlanner {
    /// Creates a [`FailoverPlanner`] with the given configuration.
    pub const fn new(config: FailoverConfig) -> Self {
        Self { config }
    }

    /// Maximum total execution attempts permitted per routed turn.
    pub const fn max_attempts(&self) -> usize {
        self.config.max_attempts
    }

    /// Builds a provider-diverse [`FailoverChain`] from utility-sorted `ranked` candidates.
    pub fn build_chain(&self, ranked: &[ScoredCandidate]) -> Option<FailoverChain> {
        let primary = ranked.first()?.clone();
        if ranked.len() <= 1 || self.config.max_attempts <= 1 {
            return Some(FailoverChain {
                primary,
                fallbacks: Vec::new(),
            });
        }

        let max_fb = self.config.max_attempts - 1;
        let mut remaining: Vec<ScoredCandidate> = ranked[1..].to_vec();
        let mut fallbacks: Vec<ScoredCandidate> = Vec::with_capacity(max_fb);
        let mut last_provider = primary.endpoint.provider;

        while fallbacks.len() < max_fb && !remaining.is_empty() {
            let pick_idx = if self.config.enforce_provider_diversity {
                remaining
                    .iter()
                    .position(|c| c.endpoint.provider != last_provider)
                    .unwrap_or(0)
            } else {
                0
            };
            let chosen = remaining.remove(pick_idx);
            last_provider = chosen.endpoint.provider;
            fallbacks.push(chosen);
        }

        Some(FailoverChain { primary, fallbacks })
    }

    /// Determines the optimal next recovery step given `failed_endpoint`, `failure`, `attempt_number`,
    /// `already_tried_ids`, and all `ranked_pool` survivors.
    pub fn select_next_hop(
        &self,
        failed_endpoint: &ModelEndpoint,
        failure: &UpstreamFailureKind,
        attempt_number: usize,
        already_tried_ids: &[String],
        ranked_pool: &[ScoredCandidate],
    ) -> FailoverDecision {
        if !failure.is_recoverable() {
            return FailoverDecision::Abort {
                reason: format!(
                    "fatal non-retryable error on `{}`: {:?}",
                    failed_endpoint.endpoint_id, failure
                ),
            };
        }
        if attempt_number >= self.config.max_attempts {
            return FailoverDecision::Abort {
                reason: format!(
                    "exhausted max failover attempts ({})",
                    self.config.max_attempts
                ),
            };
        }

        let untried: Vec<&ScoredCandidate> = ranked_pool
            .iter()
            .filter(|c| !already_tried_ids.contains(&c.endpoint.endpoint_id))
            .collect();

        if untried.is_empty() {
            return FailoverDecision::Abort {
                reason: "no untried admissible fallback endpoints remain".to_owned(),
            };
        }

        // 1. Context window overflow -> pick highest-utility endpoint with strictly larger context window.
        if failure.requires_larger_context_window() {
            if let Some(larger) = untried.iter().find(|c| {
                c.endpoint.capabilities.max_context_tokens
                    > failed_endpoint.capabilities.max_context_tokens
            }) {
                return self.make_switch(
                    failed_endpoint,
                    &larger.endpoint,
                    attempt_number,
                    "escalated_to_larger_context_window",
                );
            }
            return FailoverDecision::Abort {
                reason: "no fallback endpoint offers a larger context window".to_owned(),
            };
        }

        // 2. Malformed tool call / JSON Schema failure -> Cascade Escalation to strictly higher ModelTier!
        if failure.triggers_tier_escalation() {
            let desired_min_tier = failed_endpoint
                .tier
                .escalate()
                .unwrap_or(ModelTier::Reasoning);
            if let Some(higher) = untried
                .iter()
                .find(|c| c.endpoint.tier >= desired_min_tier)
            {
                return self.make_switch(
                    failed_endpoint,
                    &higher.endpoint,
                    attempt_number,
                    "cascade_tier_escalation_on_schema_or_tool_error",
                );
            }
        }

        // 3. Rate-limit / 529 / 5xx / timeout -> prefer distinct ProviderFamily immediately (0ms delay!).
        if failure.prefers_cross_provider_hop() {
            if let Some(cross) = untried
                .iter()
                .find(|c| c.endpoint.provider != failed_endpoint.provider)
            {
                return self.make_switch(
                    failed_endpoint,
                    &cross.endpoint,
                    attempt_number,
                    "cross_provider_failover_on_transient_outage",
                );
            }
        }

        // 4. Default: pick highest-utility remaining untried candidate.
        let fallback = &untried[0].endpoint;
        self.make_switch(
            failed_endpoint,
            fallback,
            attempt_number,
            "utility_ranked_fallback",
        )
    }

    fn make_switch(
        &self,
        failed: &ModelEndpoint,
        next: &ModelEndpoint,
        attempt_number: usize,
        reason: &str,
    ) -> FailoverDecision {
        let cross_provider_hop = failed.provider != next.provider;
        let escalated_tier = next.tier > failed.tier;
        let backoff_delay_ms = if cross_provider_hop {
            0
        } else {
            self.compute_decorrelated_backoff_ms(attempt_number, &next.endpoint_id)
        };

        FailoverDecision::SwitchEndpoint {
            next_endpoint: next.clone(),
            backoff_delay_ms,
            escalated_tier,
            cross_provider_hop,
            reason: reason.to_owned(),
        }
    }

    fn compute_decorrelated_backoff_ms(&self, attempt_number: usize, seed_key: &str) -> u64 {
        let exp_shift = (attempt_number.saturating_sub(1)).min(5) as u32;
        let raw_exp = self
            .config
            .same_provider_base_backoff_ms
            .saturating_mul(1_u64 << exp_shift);
        // Deterministic pseudo-jitter [0.75x .. 1.25x] seeded from endpoint_id + attempt
        let hash_byte = seed_key
            .bytes()
            .fold(attempt_number as u8, |acc, b| acc.wrapping_mul(31).wrapping_add(b));
        let jitter_pct = 75 + ((hash_byte as u64) % 51);
        ((raw_exp * jitter_pct) / 100).min(self.config.max_backoff_ms)
    }
}

/// Helper mapping HTTP status codes into [`UpstreamFailureKind`].
pub fn classify_http_status(status: u16, retry_after_ms: Option<u64>) -> UpstreamFailureKind {
    match status {
        401 | 403 => UpstreamFailureKind::FatalAuthOrInvalidRequest,
        413 => UpstreamFailureKind::ContextWindowExceeded,
        429 => UpstreamFailureKind::Http429RateLimit { retry_after_ms },
        529 => UpstreamFailureKind::Http529Overloaded,
        500..=599 => UpstreamFailureKind::Http5xxServerError { status },
        _ => UpstreamFailureKind::FatalAuthOrInvalidRequest,
    }
}

/// Checks whether two endpoints belong to distinct provider fault domains.
pub const fn are_fault_isolated(a: ProviderFamily, b: ProviderFamily) -> bool {
    !matches!(
        (a, b),
        (ProviderFamily::Anthropic, ProviderFamily::Anthropic)
            | (ProviderFamily::OpenAi, ProviderFamily::OpenAi)
            | (ProviderFamily::Gemini, ProviderFamily::Gemini)
            | (ProviderFamily::DeepSeek, ProviderFamily::DeepSeek)
            | (ProviderFamily::OpenRouter, ProviderFamily::OpenRouter)
            | (ProviderFamily::LocalLlama, ProviderFamily::LocalLlama)
    )
}
