//! Adaptive Thinking-Budget (`reasoning_effort` / `thinking_tokens`) Controller.
//!
//! Dynamically calibrates test-time reasoning token allocations and provider-native wire
//! parameters across Anthropic Extended Thinking (`thinking.budget_tokens`), OpenAI Reasoning
//! (`reasoning_effort`: `minimal`..`high`), Gemini 2.5 (`thinkingConfig.thinkingBudget`), and
//! DeepSeek R1 (parameter sanitization & completion token reservation).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::context_engine::types::ProviderFamily;

use super::catalog::{ModelEndpoint, ModelTier};
use super::classifier::{LatencySensitivity, QueryClassification};

/// Discrete reasoning effort band aligned with OpenAI / LiteLLM unified effort semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffortLevel {
    Disabled,
    Minimal,
    Low,
    Medium,
    High,
}

impl ReasoningEffortLevel {
    /// OpenAI `reasoning_effort` wire string (`None` when `Disabled`).
    pub const fn openai_wire_str(self) -> Option<&'static str> {
        match self {
            Self::Disabled => None,
            Self::Minimal => Some("minimal"),
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
        }
    }
}

/// Configuration governing thinking token budgets and retry step-up multipliers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThinkingBudgetConfig {
    /// Minimum `reasoning_intensity` `[0.0, 1.0]` required before activating thinking on `Standard`/`Frontier` models.
    pub min_intensity_for_optional_thinking: f64,
    /// Minimum Anthropic `budget_tokens` allowed by the Anthropic Messages API (`1024`).
    pub anthropic_min_budget_tokens: usize,
    /// Maximum thinking budget cap in tokens across any single turn.
    pub max_thinking_budget_tokens: usize,
    /// Multiplicative step-up applied per consecutive validation/build retry (`1.5^attempt`).
    pub retry_step_up_factor: f64,
    /// Minimum output prose/tool headroom reserved above `thinking_tokens` inside `max_tokens`.
    pub min_visible_output_headroom_tokens: usize,
}

impl Default for ThinkingBudgetConfig {
    fn default() -> Self {
        Self {
            min_intensity_for_optional_thinking: 0.36,
            anthropic_min_budget_tokens: 1_024,
            max_thinking_budget_tokens: 24_576,
            retry_step_up_factor: 1.5,
            min_visible_output_headroom_tokens: 2_048,
        }
    }
}

/// Provider-ready reasoning parameters & sanitized sampling flags emitted by [`ThinkingBudgetController`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThinkingDirective {
    pub enabled: bool,
    pub effort_level: ReasoningEffortLevel,
    pub thinking_budget_tokens: usize,
    pub recommended_max_output_tokens: usize,
    /// True when the target reasoning endpoint forbids custom `temperature` / `top_p` parameters
    /// (e.g., Anthropic extended thinking requires default temperature 1.0; DeepSeek R1 / o3 ignore/reject sampling overrides).
    pub enforce_reasoning_sampling_constraints: bool,
    pub provider_wire_fragment: Value,
}

/// Computes optimal thinking budgets per turn and renders provider-specific wire configurations.
#[derive(Debug, Clone, Default)]
pub struct ThinkingBudgetController {
    config: ThinkingBudgetConfig,
}

impl ThinkingBudgetController {
    /// Creates a new [`ThinkingBudgetController`].
    pub const fn new(config: ThinkingBudgetConfig) -> Self {
        Self { config }
    }

    /// Computes a [`ThinkingDirective`] for `endpoint` given `classification`, `retry_attempt`,
    /// `prompt_tokens`, and `latency_sensitivity`.
    pub fn compute_directive(
        &self,
        endpoint: &ModelEndpoint,
        classification: &QueryClassification,
        retry_attempt: usize,
        prompt_tokens: usize,
        expected_visible_output_tokens: usize,
        latency_sensitivity: LatencySensitivity,
    ) -> ThinkingDirective {
        let visible_floor = expected_visible_output_tokens
            .max(self.config.min_visible_output_headroom_tokens)
            .min(endpoint.capabilities.max_output_tokens);

        if !endpoint.capabilities.supports_extended_thinking {
            return disabled_directive(visible_floor);
        }

        // Disable optional thinking on RealtimeSubSecond unless endpoint is a dedicated Reasoning model
        // or we are actively retrying a failed attempt.
        let is_dedicated_reasoner = endpoint.tier == ModelTier::Reasoning;
        if latency_sensitivity == LatencySensitivity::RealtimeSubSecond
            && !is_dedicated_reasoner
            && retry_attempt == 0
        {
            return disabled_directive(visible_floor);
        }

        let effective_intensity = (classification.reasoning_intensity
            + (retry_attempt as f64) * 0.18)
            .clamp(0.0, 1.0);

        if !is_dedicated_reasoner
            && effective_intensity < self.config.min_intensity_for_optional_thinking
        {
            return disabled_directive(visible_floor);
        }

        let effort_level = if effective_intensity >= 0.80 {
            ReasoningEffortLevel::High
        } else if effective_intensity >= 0.58 {
            ReasoningEffortLevel::Medium
        } else if effective_intensity >= 0.40 {
            ReasoningEffortLevel::Low
        } else {
            ReasoningEffortLevel::Minimal
        };

        let base_tokens: usize = match effort_level {
            ReasoningEffortLevel::Disabled => 0,
            ReasoningEffortLevel::Minimal => 1_024,
            ReasoningEffortLevel::Low => 2_048,
            ReasoningEffortLevel::Medium => 6_144,
            ReasoningEffortLevel::High => 16_384,
        };

        let step_multiplier = self
            .config
            .retry_step_up_factor
            .powi(retry_attempt.min(3) as i32);
        let scaled = ((base_tokens as f64) * step_multiplier).round() as usize;

        // Clamp against remaining context window headroom AND endpoint max_output_tokens.
        let context_headroom = endpoint
            .capabilities
            .max_context_tokens
            .saturating_sub(prompt_tokens)
            .saturating_sub(visible_floor);
        let max_output_headroom = endpoint
            .capabilities
            .max_output_tokens
            .saturating_sub(visible_floor);
        let physical_ceiling = context_headroom
            .min(max_output_headroom)
            .min(self.config.max_thinking_budget_tokens);

        if endpoint.provider == ProviderFamily::Anthropic
            && physical_ceiling < self.config.anthropic_min_budget_tokens
        {
            return disabled_directive(visible_floor);
        }
        if physical_ceiling < 256 {
            return disabled_directive(visible_floor);
        }

        let thinking_budget_tokens = if endpoint.provider == ProviderFamily::Anthropic {
            scaled
                .max(self.config.anthropic_min_budget_tokens)
                .min(physical_ceiling)
        } else {
            scaled.max(256).min(physical_ceiling)
        };

        let recommended_max_output_tokens = (thinking_budget_tokens + visible_floor)
            .min(endpoint.capabilities.max_output_tokens);

        let (provider_wire_fragment, enforce_sampling) =
            build_provider_thinking_wire(endpoint, effort_level, thinking_budget_tokens, recommended_max_output_tokens);

        ThinkingDirective {
            enabled: true,
            effort_level,
            thinking_budget_tokens,
            recommended_max_output_tokens,
            enforce_reasoning_sampling_constraints: enforce_sampling,
            provider_wire_fragment,
        }
    }
}

fn disabled_directive(max_output_tokens: usize) -> ThinkingDirective {
    ThinkingDirective {
        enabled: false,
        effort_level: ReasoningEffortLevel::Disabled,
        thinking_budget_tokens: 0,
        recommended_max_output_tokens: max_output_tokens,
        enforce_reasoning_sampling_constraints: false,
        provider_wire_fragment: json!({}),
    }
}

fn build_provider_thinking_wire(
    endpoint: &ModelEndpoint,
    effort: ReasoningEffortLevel,
    thinking_tokens: usize,
    max_output_tokens: usize,
) -> (Value, bool) {
    match endpoint.provider {
        ProviderFamily::Anthropic => (
            json!({
                "max_tokens": max_output_tokens,
                "thinking": {
                    "type": "enabled",
                    "budget_tokens": thinking_tokens,
                }
            }),
            true,
        ),
        ProviderFamily::OpenAi => (
            json!({
                "reasoning_effort": effort.openai_wire_str().unwrap_or("medium"),
                "max_completion_tokens": max_output_tokens,
            }),
            true,
        ),
        ProviderFamily::Gemini => (
            json!({
                "generationConfig": {
                    "maxOutputTokens": max_output_tokens,
                    "thinkingConfig": {
                        "thinkingBudget": thinking_tokens,
                        "includeThoughts": true,
                    }
                }
            }),
            false,
        ),
        ProviderFamily::DeepSeek => (
            json!({
                "max_tokens": max_output_tokens,
            }),
            endpoint.tier == ModelTier::Reasoning,
        ),
        ProviderFamily::OpenRouter | ProviderFamily::LocalLlama => (
            json!({
                "max_tokens": max_output_tokens,
                "reasoning": {
                    "effort": effort.openai_wire_str().unwrap_or("medium"),
                    "max_tokens": thinking_tokens,
                }
            }),
            false,
        ),
    }
}
