//! Multi-Provider Model Tier, Pricing & Capability Catalog.
//!
//! Defines [`ModelTier`] (`Fast`, `Standard`, `Frontier`, `Reasoning`), multimodal & structured-output
//! [`ModelCapabilities`], KV-cache-aware [`ModelPricing`], and a calibrated production
//! [`ModelCatalog`] spanning Anthropic, OpenAI, Google Gemini, DeepSeek, and local endpoints.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::context_engine::types::ProviderFamily;

/// Capability & intelligence tier used by RouteLLM-style routing policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    /// Low-latency, low-cost tier for classification, extraction, patrol, and simple lookups.
    Fast = 0,
    /// Balanced general-purpose tier for everyday coding, tool orchestration, and summarization.
    Standard = 1,
    /// High-capability flagship tier for multi-file synthesis, architecture, and subtle debugging.
    Frontier = 2,
    /// Dedicated test-time compute / extended chain-of-thought tier for hard algorithmic tasks.
    Reasoning = 3,
}

impl ModelTier {
    /// Snake-case tier name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Standard => "standard",
            Self::Frontier => "frontier",
            Self::Reasoning => "reasoning",
        }
    }

    /// Returns the next higher capability tier for cascade escalation, if one exists.
    pub const fn escalate(self) -> Option<Self> {
        match self {
            Self::Fast => Some(Self::Standard),
            Self::Standard => Some(Self::Frontier),
            Self::Frontier => Some(Self::Reasoning),
            Self::Reasoning => None,
        }
    }

    /// Numeric capability ordinal `0..=3`.
    pub const fn ordinal(self) -> u8 {
        self as u8
    }
}

/// Input/output modalities supported by an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Vision,
    Audio,
    DocumentPdf,
    Video,
}

/// Per-1M-token USD pricing structure including warm KV-cache read & cold cache write rates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_usd_per_1m: f64,
    pub cached_input_usd_per_1m: f64,
    pub cache_write_usd_per_1m: f64,
    pub output_usd_per_1m: f64,
    pub reasoning_usd_per_1m: f64,
}

impl ModelPricing {
    /// Estimates expected USD cost for a single turn given warm cached prefix tokens, cold input
    /// tokens, expected output tokens, and reserved thinking tokens.
    pub fn estimate_turn_cost_usd(
        &self,
        warm_cached_tokens: usize,
        cold_input_tokens: usize,
        expected_output_tokens: usize,
        thinking_tokens: usize,
    ) -> f64 {
        let warm = (warm_cached_tokens as f64 / 1_000_000.0) * self.cached_input_usd_per_1m;
        let cold = (cold_input_tokens as f64 / 1_000_000.0) * self.input_usd_per_1m;
        let out = (expected_output_tokens as f64 / 1_000_000.0) * self.output_usd_per_1m;
        let think = (thinking_tokens as f64 / 1_000_000.0) * self.reasoning_usd_per_1m;
        warm + cold + out + think
    }
}

/// Functional capabilities and baseline performance characteristics of a model endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub modalities: BTreeSet<Modality>,
    pub max_context_tokens: usize,
    pub max_output_tokens: usize,
    pub supports_tools: bool,
    pub supports_parallel_tools: bool,
    pub supports_strict_json_schema: bool,
    pub supports_extended_thinking: bool,
    /// Calibrated Arena/SWE-bench quality prior `[0.0, 1.0]`.
    pub quality_prior: f64,
    /// Nominal Time-To-First-Token in milliseconds under normal load.
    pub baseline_ttft_ms: f64,
    /// Nominal output generation throughput in tokens/second.
    pub baseline_tokens_per_sec: f64,
}

/// Registered model endpoint candidate inside [`ModelCatalog`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelEndpoint {
    pub endpoint_id: String,
    pub provider: ProviderFamily,
    pub model_id: String,
    pub tier: ModelTier,
    pub pricing: ModelPricing,
    pub capabilities: ModelCapabilities,
    pub rpm_limit: u32,
    pub tpm_limit: u64,
    pub enabled: bool,
}

/// Registry of candidate model endpoints available to [`super::AdaptiveModelRouter`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelCatalog {
    endpoints: BTreeMap<String, ModelEndpoint>,
}

impl ModelCatalog {
    /// Creates an empty catalog.
    pub fn new() -> Self {
        Self {
            endpoints: BTreeMap::new(),
        }
    }

    /// Creates a catalog pre-populated with calibrated multi-provider production endpoints
    /// across `Fast`, `Standard`, `Frontier`, and `Reasoning` tiers.
    pub fn default_production_catalog() -> Self {
        let mut cat = Self::new();
        let text_vision = BTreeSet::from([Modality::Text, Modality::Vision, Modality::DocumentPdf]);
        let multimodal_all = BTreeSet::from([
            Modality::Text,
            Modality::Vision,
            Modality::Audio,
            Modality::DocumentPdf,
            Modality::Video,
        ]);
        let text_only = BTreeSet::from([Modality::Text]);

        // --- FAST TIER ---
        cat.register(ModelEndpoint {
            endpoint_id: "anthropic/claude-haiku-4-5".to_owned(),
            provider: ProviderFamily::Anthropic,
            model_id: "claude-haiku-4-5-20251001".to_owned(),
            tier: ModelTier::Fast,
            pricing: ModelPricing {
                input_usd_per_1m: 0.80,
                cached_input_usd_per_1m: 0.08,
                cache_write_usd_per_1m: 1.00,
                output_usd_per_1m: 4.00,
                reasoning_usd_per_1m: 4.00,
            },
            capabilities: ModelCapabilities {
                modalities: text_vision.clone(),
                max_context_tokens: 200_000,
                max_output_tokens: 8_192,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: false,
                quality_prior: 0.74,
                baseline_ttft_ms: 290.0,
                baseline_tokens_per_sec: 125.0,
            },
            rpm_limit: 4_000,
            tpm_limit: 400_000,
            enabled: true,
        });

        cat.register(ModelEndpoint {
            endpoint_id: "openai/gpt-4.1-mini".to_owned(),
            provider: ProviderFamily::OpenAi,
            model_id: "gpt-4.1-mini".to_owned(),
            tier: ModelTier::Fast,
            pricing: ModelPricing {
                input_usd_per_1m: 0.40,
                cached_input_usd_per_1m: 0.10,
                cache_write_usd_per_1m: 0.40,
                output_usd_per_1m: 1.60,
                reasoning_usd_per_1m: 1.60,
            },
            capabilities: ModelCapabilities {
                modalities: text_vision.clone(),
                max_context_tokens: 1_000_000,
                max_output_tokens: 32_768,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: false,
                quality_prior: 0.73,
                baseline_ttft_ms: 260.0,
                baseline_tokens_per_sec: 140.0,
            },
            rpm_limit: 5_000,
            tpm_limit: 800_000,
            enabled: true,
        });

        cat.register(ModelEndpoint {
            endpoint_id: "gemini/gemini-2.5-flash".to_owned(),
            provider: ProviderFamily::Gemini,
            model_id: "gemini-2.5-flash".to_owned(),
            tier: ModelTier::Fast,
            pricing: ModelPricing {
                input_usd_per_1m: 0.30,
                cached_input_usd_per_1m: 0.075,
                cache_write_usd_per_1m: 0.35,
                output_usd_per_1m: 2.50,
                reasoning_usd_per_1m: 2.50,
            },
            capabilities: ModelCapabilities {
                modalities: multimodal_all.clone(),
                max_context_tokens: 1_048_576,
                max_output_tokens: 65_536,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: true,
                quality_prior: 0.76,
                baseline_ttft_ms: 240.0,
                baseline_tokens_per_sec: 165.0,
            },
            rpm_limit: 4_000,
            tpm_limit: 1_000_000,
            enabled: true,
        });

        // --- STANDARD TIER ---
        cat.register(ModelEndpoint {
            endpoint_id: "anthropic/claude-sonnet-4".to_owned(),
            provider: ProviderFamily::Anthropic,
            model_id: "claude-sonnet-4-20250514".to_owned(),
            tier: ModelTier::Standard,
            pricing: ModelPricing {
                input_usd_per_1m: 3.00,
                cached_input_usd_per_1m: 0.30,
                cache_write_usd_per_1m: 3.75,
                output_usd_per_1m: 15.00,
                reasoning_usd_per_1m: 15.00,
            },
            capabilities: ModelCapabilities {
                modalities: text_vision.clone(),
                max_context_tokens: 200_000,
                max_output_tokens: 64_000,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: true,
                quality_prior: 0.89,
                baseline_ttft_ms: 520.0,
                baseline_tokens_per_sec: 78.0,
            },
            rpm_limit: 2_000,
            tpm_limit: 400_000,
            enabled: true,
        });

        cat.register(ModelEndpoint {
            endpoint_id: "openai/gpt-4.1".to_owned(),
            provider: ProviderFamily::OpenAi,
            model_id: "gpt-4.1".to_owned(),
            tier: ModelTier::Standard,
            pricing: ModelPricing {
                input_usd_per_1m: 2.00,
                cached_input_usd_per_1m: 0.50,
                cache_write_usd_per_1m: 2.00,
                output_usd_per_1m: 8.00,
                reasoning_usd_per_1m: 8.00,
            },
            capabilities: ModelCapabilities {
                modalities: text_vision.clone(),
                max_context_tokens: 1_000_000,
                max_output_tokens: 32_768,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: false,
                quality_prior: 0.87,
                baseline_ttft_ms: 480.0,
                baseline_tokens_per_sec: 85.0,
            },
            rpm_limit: 3_000,
            tpm_limit: 600_000,
            enabled: true,
        });

        cat.register(ModelEndpoint {
            endpoint_id: "deepseek/deepseek-chat".to_owned(),
            provider: ProviderFamily::DeepSeek,
            model_id: "deepseek-chat".to_owned(),
            tier: ModelTier::Standard,
            pricing: ModelPricing {
                input_usd_per_1m: 0.27,
                cached_input_usd_per_1m: 0.07,
                cache_write_usd_per_1m: 0.27,
                output_usd_per_1m: 1.10,
                reasoning_usd_per_1m: 1.10,
            },
            capabilities: ModelCapabilities {
                modalities: text_only.clone(),
                max_context_tokens: 128_000,
                max_output_tokens: 8_192,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: false,
                quality_prior: 0.84,
                baseline_ttft_ms: 610.0,
                baseline_tokens_per_sec: 62.0,
            },
            rpm_limit: 2_000,
            tpm_limit: 300_000,
            enabled: true,
        });

        // --- FRONTIER TIER ---
        cat.register(ModelEndpoint {
            endpoint_id: "anthropic/claude-opus-4".to_owned(),
            provider: ProviderFamily::Anthropic,
            model_id: "claude-opus-4-20250514".to_owned(),
            tier: ModelTier::Frontier,
            pricing: ModelPricing {
                input_usd_per_1m: 15.00,
                cached_input_usd_per_1m: 1.50,
                cache_write_usd_per_1m: 18.75,
                output_usd_per_1m: 75.00,
                reasoning_usd_per_1m: 75.00,
            },
            capabilities: ModelCapabilities {
                modalities: text_vision,
                max_context_tokens: 200_000,
                max_output_tokens: 32_000,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: true,
                quality_prior: 0.96,
                baseline_ttft_ms: 920.0,
                baseline_tokens_per_sec: 46.0,
            },
            rpm_limit: 1_000,
            tpm_limit: 200_000,
            enabled: true,
        });

        cat.register(ModelEndpoint {
            endpoint_id: "gemini/gemini-2.5-pro".to_owned(),
            provider: ProviderFamily::Gemini,
            model_id: "gemini-2.5-pro".to_owned(),
            tier: ModelTier::Frontier,
            pricing: ModelPricing {
                input_usd_per_1m: 1.25,
                cached_input_usd_per_1m: 0.31,
                cache_write_usd_per_1m: 1.45,
                output_usd_per_1m: 10.00,
                reasoning_usd_per_1m: 10.00,
            },
            capabilities: ModelCapabilities {
                modalities: multimodal_all,
                max_context_tokens: 1_048_576,
                max_output_tokens: 65_536,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: true,
                quality_prior: 0.94,
                baseline_ttft_ms: 780.0,
                baseline_tokens_per_sec: 68.0,
            },
            rpm_limit: 1_500,
            tpm_limit: 500_000,
            enabled: true,
        });

        // --- REASONING TIER ---
        cat.register(ModelEndpoint {
            endpoint_id: "openai/o3".to_owned(),
            provider: ProviderFamily::OpenAi,
            model_id: "o3".to_owned(),
            tier: ModelTier::Reasoning,
            pricing: ModelPricing {
                input_usd_per_1m: 2.00,
                cached_input_usd_per_1m: 0.50,
                cache_write_usd_per_1m: 2.00,
                output_usd_per_1m: 8.00,
                reasoning_usd_per_1m: 8.00,
            },
            capabilities: ModelCapabilities {
                modalities: BTreeSet::from([Modality::Text, Modality::Vision]),
                max_context_tokens: 200_000,
                max_output_tokens: 100_000,
                supports_tools: true,
                supports_parallel_tools: true,
                supports_strict_json_schema: true,
                supports_extended_thinking: true,
                quality_prior: 0.98,
                baseline_ttft_ms: 1_450.0,
                baseline_tokens_per_sec: 72.0,
            },
            rpm_limit: 1_500,
            tpm_limit: 300_000,
            enabled: true,
        });

        cat.register(ModelEndpoint {
            endpoint_id: "deepseek/deepseek-reasoner".to_owned(),
            provider: ProviderFamily::DeepSeek,
            model_id: "deepseek-reasoner".to_owned(),
            tier: ModelTier::Reasoning,
            pricing: ModelPricing {
                input_usd_per_1m: 0.55,
                cached_input_usd_per_1m: 0.14,
                cache_write_usd_per_1m: 0.55,
                output_usd_per_1m: 2.19,
                reasoning_usd_per_1m: 2.19,
            },
            capabilities: ModelCapabilities {
                modalities: text_only,
                max_context_tokens: 128_000,
                max_output_tokens: 64_000,
                supports_tools: true,
                supports_parallel_tools: false,
                supports_strict_json_schema: false,
                supports_extended_thinking: true,
                quality_prior: 0.93,
                baseline_ttft_ms: 1_100.0,
                baseline_tokens_per_sec: 54.0,
            },
            rpm_limit: 1_000,
            tpm_limit: 250_000,
            enabled: true,
        });

        cat
    }

    /// Inserts or replaces a [`ModelEndpoint`] in the catalog.
    pub fn register(&mut self, endpoint: ModelEndpoint) {
        self.endpoints
            .insert(endpoint.endpoint_id.clone(), endpoint);
    }

    /// Looks up an endpoint by `endpoint_id`.
    pub fn get(&self, endpoint_id: &str) -> Option<&ModelEndpoint> {
        self.endpoints.get(endpoint_id)
    }

    /// Enables or disables an endpoint dynamically without deleting its metadata.
    pub fn set_enabled(&mut self, endpoint_id: &str, enabled: bool) -> bool {
        if let Some(ep) = self.endpoints.get_mut(endpoint_id) {
            ep.enabled = enabled;
            true
        } else {
            false
        }
    }

    /// Iterates over all enabled endpoints in deterministic `endpoint_id` order.
    pub fn enabled_endpoints(&self) -> impl Iterator<Item = &ModelEndpoint> {
        self.endpoints.values().filter(|e| e.enabled)
    }

    /// Total count of registered endpoints (enabled + disabled).
    pub fn len(&self) -> usize {
        self.endpoints.len()
    }

    /// Returns true if no endpoints are registered.
    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }
}
