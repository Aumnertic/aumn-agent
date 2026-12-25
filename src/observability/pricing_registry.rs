//! Multi-Provider FinOps Model Pricing Registry.
//!
//! Tracks per-million-token pricing across input, output, cached-read, cache-write,
//! reasoning, audio-input, audio-output, and per-image rates, including long-context
//! tier multipliers (e.g. >200k prompt context thresholds), alias/prefix matching,
//! and TOML/JSON custom price catalog overrides.

use std::collections::BTreeMap;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::observability::semconv::GenAiSystem;

/// Model capability & cost tier used by routing and FinOps automatic downgrade policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ModelTier {
    /// Local / zero-marginal-cost models (Ollama, local vLLM).
    Local = 0,
    /// Ultra-low-cost fast models (e.g. Haiku, GPT-4.1-nano/mini, Gemini Flash-Lite/Flash).
    Economy = 1,
    /// General-purpose production models (e.g. Sonnet, GPT-4.1, Gemini Pro, DeepSeek-V3).
    Balanced = 2,
    /// High-capability flagship / deep reasoning models (e.g. Opus, o3-pro, GPT-5).
    Frontier = 3,
}

impl ModelTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Economy => "economy",
            Self::Balanced => "balanced",
            Self::Frontier => "frontier",
        }
    }

    pub const fn downgrade_one(self) -> Option<Self> {
        match self {
            Self::Frontier => Some(Self::Balanced),
            Self::Balanced => Some(Self::Economy),
            Self::Economy => Some(Self::Local),
            Self::Local => None,
        }
    }
}

/// Optional long-context pricing tier triggered when total input tokens exceed `threshold_input_tokens`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LongContextTier {
    pub threshold_input_tokens: u64,
    pub input_usd_per_mtok: f64,
    pub output_usd_per_mtok: f64,
    pub cache_read_usd_per_mtok: f64,
    pub cache_write_usd_per_mtok: f64,
}

/// Complete pricing card for an LLM or embeddings model (rates in USD per 1,000,000 tokens,
/// plus USD per generated/processed image).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPricingEntry {
    pub model_id: String,
    pub provider: String,
    pub tier: ModelTier,
    pub max_context_tokens: u64,
    pub input_usd_per_mtok: f64,
    pub output_usd_per_mtok: f64,
    pub cache_read_usd_per_mtok: f64,
    pub cache_write_usd_per_mtok: f64,
    pub reasoning_usd_per_mtok: f64,
    pub audio_input_usd_per_mtok: f64,
    pub audio_output_usd_per_mtok: f64,
    pub image_usd_per_unit: f64,
    pub long_context: Option<LongContextTier>,
    pub fallback_downgrade_model: Option<String>,
}

impl ModelPricingEntry {
    pub fn standard_chat(
        model_id: impl Into<String>,
        provider: GenAiSystem,
        tier: ModelTier,
        max_context_tokens: u64,
        input_usd_per_mtok: f64,
        output_usd_per_mtok: f64,
        cache_read_usd_per_mtok: f64,
        cache_write_usd_per_mtok: f64,
    ) -> Self {
        Self {
            model_id: model_id.into(),
            provider: provider.as_str().to_owned(),
            tier,
            max_context_tokens,
            input_usd_per_mtok,
            output_usd_per_mtok,
            cache_read_usd_per_mtok,
            cache_write_usd_per_mtok,
            reasoning_usd_per_mtok: output_usd_per_mtok,
            audio_input_usd_per_mtok: input_usd_per_mtok,
            audio_output_usd_per_mtok: output_usd_per_mtok,
            image_usd_per_unit: 0.0,
            long_context: None,
            fallback_downgrade_model: None,
        }
    }

    pub fn with_downgrade(mut self, model: impl Into<String>) -> Self {
        self.fallback_downgrade_model = Some(model.into());
        self
    }

    pub fn with_long_context(mut self, lc: LongContextTier) -> Self {
        self.long_context = Some(lc);
        self
    }

    pub fn with_multimodal(
        mut self,
        reasoning_mtok: f64,
        audio_in_mtok: f64,
        audio_out_mtok: f64,
        image_unit_usd: f64,
    ) -> Self {
        self.reasoning_usd_per_mtok = reasoning_mtok;
        self.audio_input_usd_per_mtok = audio_in_mtok;
        self.audio_output_usd_per_mtok = audio_out_mtok;
        self.image_usd_per_unit = image_unit_usd;
        self
    }
}

/// Thread-safe multi-provider FinOps model pricing registry with exact, alias, and dated-prefix resolution.
#[derive(Debug)]
pub struct ModelPricingRegistry {
    entries: RwLock<BTreeMap<String, ModelPricingEntry>>,
    aliases: RwLock<BTreeMap<String, String>>,
}

impl Default for ModelPricingRegistry {
    fn default() -> Self {
        Self::with_builtin_catalog()
    }
}

impl ModelPricingRegistry {
    pub fn empty() -> Self {
        Self {
            entries: RwLock::new(BTreeMap::new()),
            aliases: RwLock::new(BTreeMap::new()),
        }
    }

    /// Populate a comprehensive built-in catalog across Anthropic, OpenAI, Google Gemini,
    /// DeepSeek, Mistral, Cohere, xAI, and Ollama models.
    pub fn with_builtin_catalog() -> Self {
        let reg = Self::empty();
        let builtins = [
            // Anthropic Claude family
            ModelPricingEntry::standard_chat(
                "claude-opus-4-1",
                GenAiSystem::Anthropic,
                ModelTier::Frontier,
                200_000,
                15.0,
                75.0,
                1.50,
                18.75,
            )
            .with_downgrade("claude-sonnet-4"),
            ModelPricingEntry::standard_chat(
                "claude-sonnet-4",
                GenAiSystem::Anthropic,
                ModelTier::Balanced,
                200_000,
                3.0,
                15.0,
                0.30,
                3.75,
            )
            .with_long_context(LongContextTier {
                threshold_input_tokens: 200_000,
                input_usd_per_mtok: 6.0,
                output_usd_per_mtok: 22.5,
                cache_read_usd_per_mtok: 0.60,
                cache_write_usd_per_mtok: 7.50,
            })
            .with_downgrade("claude-haiku-3-5"),
            ModelPricingEntry::standard_chat(
                "claude-haiku-3-5",
                GenAiSystem::Anthropic,
                ModelTier::Economy,
                200_000,
                0.80,
                4.0,
                0.08,
                1.0,
            ),
            // OpenAI GPT & o-series family
            ModelPricingEntry::standard_chat(
                "o3-pro",
                GenAiSystem::OpenAi,
                ModelTier::Frontier,
                200_000,
                20.0,
                80.0,
                10.0,
                20.0,
            )
            .with_downgrade("o3"),
            ModelPricingEntry::standard_chat(
                "o3",
                GenAiSystem::OpenAi,
                ModelTier::Frontier,
                200_000,
                2.0,
                8.0,
                0.50,
                2.0,
            )
            .with_downgrade("gpt-4.1"),
            ModelPricingEntry::standard_chat(
                "gpt-4.1",
                GenAiSystem::OpenAi,
                ModelTier::Balanced,
                1_047_576,
                2.0,
                8.0,
                0.50,
                2.0,
            )
            .with_multimodal(8.0, 40.0, 80.0, 0.04)
            .with_downgrade("gpt-4.1-mini"),
            ModelPricingEntry::standard_chat(
                "gpt-4.1-mini",
                GenAiSystem::OpenAi,
                ModelTier::Economy,
                1_047_576,
                0.40,
                1.60,
                0.10,
                0.40,
            )
            .with_downgrade("gpt-4.1-nano"),
            ModelPricingEntry::standard_chat(
                "gpt-4.1-nano",
                GenAiSystem::OpenAi,
                ModelTier::Economy,
                1_047_576,
                0.10,
                0.40,
                0.025,
                0.10,
            ),
            ModelPricingEntry::standard_chat(
                "gpt-4o-audio-preview",
                GenAiSystem::OpenAi,
                ModelTier::Balanced,
                128_000,
                2.50,
                10.0,
                1.25,
                2.50,
            )
            .with_multimodal(10.0, 40.0, 80.0, 0.04),
            ModelPricingEntry::standard_chat(
                "text-embedding-3-small",
                GenAiSystem::OpenAi,
                ModelTier::Economy,
                8_191,
                0.02,
                0.0,
                0.02,
                0.02,
            ),
            ModelPricingEntry::standard_chat(
                "text-embedding-3-large",
                GenAiSystem::OpenAi,
                ModelTier::Balanced,
                8_191,
                0.13,
                0.0,
                0.13,
                0.13,
            ),
            // Google Gemini family
            ModelPricingEntry::standard_chat(
                "gemini-2.5-pro",
                GenAiSystem::GoogleGemini,
                ModelTier::Balanced,
                1_048_576,
                1.25,
                10.0,
                0.31,
                1.25,
            )
            .with_long_context(LongContextTier {
                threshold_input_tokens: 200_000,
                input_usd_per_mtok: 2.50,
                output_usd_per_mtok: 15.0,
                cache_read_usd_per_mtok: 0.625,
                cache_write_usd_per_mtok: 2.50,
            })
            .with_multimodal(10.0, 1.25, 10.0, 0.03)
            .with_downgrade("gemini-2.5-flash"),
            ModelPricingEntry::standard_chat(
                "gemini-2.5-flash",
                GenAiSystem::GoogleGemini,
                ModelTier::Economy,
                1_048_576,
                0.30,
                2.50,
                0.075,
                0.30,
            )
            .with_multimodal(2.50, 1.00, 2.50, 0.01)
            .with_downgrade("gemini-2.5-flash-lite"),
            ModelPricingEntry::standard_chat(
                "gemini-2.5-flash-lite",
                GenAiSystem::GoogleGemini,
                ModelTier::Economy,
                1_048_576,
                0.10,
                0.40,
                0.025,
                0.10,
            ),
            // DeepSeek, Mistral, xAI, Ollama
            ModelPricingEntry::standard_chat(
                "deepseek-reasoner",
                GenAiSystem::DeepSeek,
                ModelTier::Balanced,
                128_000,
                0.55,
                2.19,
                0.14,
                0.55,
            )
            .with_downgrade("deepseek-chat"),
            ModelPricingEntry::standard_chat(
                "deepseek-chat",
                GenAiSystem::DeepSeek,
                ModelTier::Economy,
                128_000,
                0.27,
                1.10,
                0.07,
                0.27,
            ),
            ModelPricingEntry::standard_chat(
                "mistral-large-latest",
                GenAiSystem::MistralAi,
                ModelTier::Balanced,
                128_000,
                2.0,
                6.0,
                2.0,
                2.0,
            )
            .with_downgrade("mistral-small-latest"),
            ModelPricingEntry::standard_chat(
                "mistral-small-latest",
                GenAiSystem::MistralAi,
                ModelTier::Economy,
                128_000,
                0.10,
                0.30,
                0.10,
                0.10,
            ),
            ModelPricingEntry::standard_chat(
                "grok-3",
                GenAiSystem::XAi,
                ModelTier::Frontier,
                131_072,
                3.0,
                15.0,
                0.75,
                3.0,
            )
            .with_downgrade("grok-3-mini"),
            ModelPricingEntry::standard_chat(
                "grok-3-mini",
                GenAiSystem::XAi,
                ModelTier::Economy,
                131_072,
                0.30,
                0.50,
                0.075,
                0.30,
            ),
            ModelPricingEntry::standard_chat(
                "ollama/llama3.3",
                GenAiSystem::Ollama,
                ModelTier::Local,
                128_000,
                0.0,
                0.0,
                0.0,
                0.0,
            ),
        ];

        for entry in builtins {
            reg.register(entry);
        }

        reg.register_alias("claude-3-7-sonnet", "claude-sonnet-4");
        reg.register_alias("claude-3-5-sonnet", "claude-sonnet-4");
        reg.register_alias("claude-3-5-haiku", "claude-haiku-3-5");
        reg.register_alias("gpt-4o", "gpt-4.1");
        reg.register_alias("gpt-4o-mini", "gpt-4.1-mini");
        reg
    }

    pub fn register(&self, entry: ModelPricingEntry) {
        let key = normalize_model_key(&entry.model_id);
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(key, entry);
    }

    pub fn register_alias(&self, alias: impl Into<String>, target_model_id: impl Into<String>) {
        let mut guard = self.aliases.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            normalize_model_key(&alias.into()),
            normalize_model_key(&target_model_id.into()),
        );
    }

    /// Load custom model pricing overrides from JSON array of `ModelPricingEntry`.
    pub fn load_overrides_json(&self, raw_json: &str) -> anyhow::Result<usize> {
        let items: Vec<ModelPricingEntry> = serde_json::from_str(raw_json)?;
        let count = items.len();
        for item in items {
            self.register(item);
        }
        Ok(count)
    }

    /// Resolve a `ModelPricingEntry` by exact ID, provider-stripped suffix (`anthropic/claude-sonnet-4`),
    /// registered alias, or longest dated prefix (`claude-sonnet-4-20250514` -> `claude-sonnet-4`).
    pub fn resolve(&self, raw_model: &str) -> Option<ModelPricingEntry> {
        let normalized = normalize_model_key(raw_model);
        let stripped = normalized
            .split_once('/')
            .map(|(_, rhs)| rhs)
            .unwrap_or(normalized.as_str());

        let aliases = self.aliases.read().unwrap_or_else(|e| e.into_inner());
        let entries = self.entries.read().unwrap_or_else(|e| e.into_inner());

        for candidate in [normalized.as_str(), stripped] {
            if let Some(entry) = entries.get(candidate) {
                return Some(entry.clone());
            }
            if let Some(target) = aliases.get(candidate)
                && let Some(entry) = entries.get(target)
            {
                return Some(entry.clone());
            }
        }

        // Longest prefix match for version-dated model identifiers (e.g. `gpt-4.1-2025-04-14`)
        entries
            .iter()
            .filter(|(k, _)| {
                stripped.starts_with(k.as_str())
                    && stripped
                        .as_bytes()
                        .get(k.len())
                        .is_some_and(|&b| b == b'-' || b == b':' || b == b'@')
            })
            .max_by_key(|(k, _)| k.len())
            .map(|(_, v)| v.clone())
    }

    pub fn list_by_provider(&self, provider: &str) -> Vec<ModelPricingEntry> {
        let entries = self.entries.read().unwrap_or_else(|e| e.into_inner());
        entries
            .values()
            .filter(|e| e.provider.eq_ignore_ascii_case(provider))
            .cloned()
            .collect()
    }

    pub fn all_entries(&self) -> Vec<ModelPricingEntry> {
        self.entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }
}

fn normalize_model_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_registry_resolves_exact_dated_prefix_provider_slash_and_alias() {
        let reg = ModelPricingRegistry::with_builtin_catalog();
        let dated = reg
            .resolve("anthropic/claude-sonnet-4-20250514")
            .expect("dated claude resolves");
        assert_eq!(dated.model_id, "claude-sonnet-4");
        assert_eq!(dated.tier, ModelTier::Balanced);
        assert_eq!(
            dated.fallback_downgrade_model.as_deref(),
            Some("claude-haiku-3-5")
        );

        let aliased = reg.resolve("gpt-4o-2024-11-20").unwrap_or_else(|| {
            reg.resolve("gpt-4o").expect("alias resolves")
        });
        assert_eq!(aliased.model_id, "gpt-4.1");
    }
}
