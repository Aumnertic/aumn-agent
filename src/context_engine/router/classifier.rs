//! RouteLLM-Style Query Complexity, Modality, Tool-Depth & Latency-Sensitivity Classifier.
//!
//! Extracts interpretable structural, lexical, multimodal, and session-error features from an
//! incoming turn and evaluates a calibrated Bradley-Terry logistic win-rate model
//! `P(strong_model_needed | features) = sigmoid(w^T * x + b)` to select the optimal [`ModelTier`].

use std::collections::BTreeSet;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_engine::types::{ContentPart, ContextMessage, ToolSchemaSpec};

use super::catalog::{Modality, ModelTier};

/// Caller-declared or inferred latency SLO profile for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LatencySensitivity {
    /// Voice live, autocomplete, or sub-second UI classification (`<= 450ms` TTFT target).
    RealtimeSubSecond,
    /// Interactive human-facing chat turn (`<= 900ms` TTFT target).
    InteractiveChat,
    /// Standard autonomous agent tool step (`<= 2500ms` TTFT target).
    StandardAgentTurn,
    /// Background batch, overnight `/goal`, or deep architectural verification.
    DeepBatchBackground,
}

impl LatencySensitivity {
    /// Default target TTFT SLO ceiling in milliseconds.
    pub const fn default_ttft_slo_ms(self) -> f64 {
        match self {
            Self::RealtimeSubSecond => 450.0,
            Self::InteractiveChat => 950.0,
            Self::StandardAgentTurn => 2_500.0,
            Self::DeepBatchBackground => 12_000.0,
        }
    }

    ///Normalized `[0.0, 1.0]` urgency weight (1.0 = ultra latency-critical).
    pub const fn urgency_score(self) -> f64 {
        match self {
            Self::RealtimeSubSecond => 1.0,
            Self::InteractiveChat => 0.65,
            Self::StandardAgentTurn => 0.30,
            Self::DeepBatchBackground => 0.05,
        }
    }
}

/// Estimated multi-step tool orchestration depth required by the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDepthHorizon {
    ZeroShotNoTools,
    SingleToolLookup,
    MultiStepPipeline,
    DeepAutonomousLoop,
}

/// Input features bundle inspected by [`QueryClassifier::classify`].
#[derive(Debug, Clone)]
pub struct ClassificationInput<'a> {
    pub messages: &'a [ContextMessage],
    pub tools: &'a [ToolSchemaSpec],
    pub estimated_prompt_tokens: usize,
    pub unresolved_error_count: usize,
    pub consecutive_retry_count: usize,
    pub requires_strict_json_schema: bool,
    pub latency_sensitivity: LatencySensitivity,
}

/// Calibrated linear weights and RouteLLM win-rate tier thresholds `tau`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassifierWeights {
    pub bias: f64,
    pub reasoning_keyword_weight: f64,
    pub code_and_ast_weight: f64,
    pub tool_depth_weight: f64,
    pub context_length_weight: f64,
    pub error_recovery_weight: f64,
    pub constraint_density_weight: f64,
    pub latency_urgency_damping: f64,
    /// Logistic win-rate threshold `P >= tau_standard` promoting `Fast -> Standard`.
    pub tau_standard: f64,
    /// Logistic win-rate threshold `P >= tau_frontier` promoting `Standard -> Frontier`.
    pub tau_frontier: f64,
    /// Logistic win-rate threshold `P >= tau_reasoning` promoting `Frontier -> Reasoning`.
    pub tau_reasoning: f64,
}

impl Default for ClassifierWeights {
    fn default() -> Self {
        Self {
            bias: -1.65,
            reasoning_keyword_weight: 2.15,
            code_and_ast_weight: 1.45,
            tool_depth_weight: 1.10,
            context_length_weight: 0.75,
            error_recovery_weight: 1.60,
            constraint_density_weight: 0.90,
            latency_urgency_damping: 0.85,
            tau_standard: 0.34,
            tau_frontier: 0.66,
            tau_reasoning: 0.84,
        }
    }
}

/// Named feature contribution explaining why a query was routed to its chosen tier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeatureContribution {
    pub feature_name: String,
    pub raw_value: f64,
    pub logit_delta: f64,
}

/// Complete multi-dimensional classification verdict emitted by [`QueryClassifier`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryClassification {
    pub recommended_tier: ModelTier,
    /// RouteLLM calibrated probability `[0.0, 1.0]` that a frontier/reasoning model outperforms a weak model.
    pub strong_model_win_probability: f64,
    pub complexity_score: f64,
    pub reasoning_intensity: f64,
    pub tool_depth_score: f64,
    pub tool_horizon: ToolDepthHorizon,
    pub latency_urgency: f64,
    pub required_modalities: BTreeSet<Modality>,
    pub requires_tools: bool,
    pub requires_strict_json_schema: bool,
    pub feature_contributions: Vec<FeatureContribution>,
}

/// RouteLLM-inspired feature extractor and logistic difficulty classifier.
#[derive(Debug, Clone)]
pub struct QueryClassifier {
    weights: ClassifierWeights,
    reasoning_re: Regex,
    architecture_re: Regex,
    code_fence_or_sym_re: Regex,
    multi_step_re: Regex,
}

impl Default for QueryClassifier {
    fn default() -> Self {
        Self::new(ClassifierWeights::default())
    }
}

impl QueryClassifier {
    /// Creates a [`QueryClassifier`] with custom weights and thresholds.
    pub fn new(weights: ClassifierWeights) -> Self {
        Self {
            weights,
            reasoning_re: Regex::new(
                r"(?i)\b(?:prove|proof|invariant|deadlock|race condition|linearizability|complexity|dynamic programming|knapsack|theorem|formal|induction|asymptotic|root cause|subtle bug|edge case|trade-?off|pareto|byzantine|soundness)\b",
            )
            .expect("valid reasoning_re"),
            architecture_re: Regex::new(
                r"(?i)\b(?:architect|refactor|redesign|multi-?file|migration|pipeline|distributed|state machine|compiler|interpreter|consensus|protocol|schema validator)\b",
            )
            .expect("valid architecture_re"),
            code_fence_or_sym_re: Regex::new(
                r"(?:```|\bfn\s+\w+|\bstruct\s+\w+|\bimpl\b|\basync\s+fn\b|diff --git|error\[E\d+\]|panicked at|::\w+)",
            )
            .expect("valid code_fence_or_sym_re"),
            multi_step_re: Regex::new(
                r"(?i)\b(?:first\b.*\bthen\b|step[- ]by[- ]step|across all|end-to-end|verify and fix|audit and|iterate until)\b",
            )
            .expect("valid multi_step_re"),
        }
    }

    /// Borrows active classifier weights.
    pub const fn weights(&self) -> &ClassifierWeights {
        &self.weights
    }

    /// Classifies an incoming request across complexity, modality, tool-depth, and latency dimensions.
    pub fn classify(&self, input: &ClassificationInput<'_>) -> QueryClassification {
        let required_modalities = detect_required_modalities(input.messages);

        // Inspect last 4 messages (focusing heaviest weight on the active user turn).
        let tail_start = input.messages.len().saturating_sub(4);
        let tail_slice = &input.messages[tail_start..];
        let mut focus_corpus = String::new();
        for msg in tail_slice {
            focus_corpus.push_str(&msg.flattened_text());
            focus_corpus.push('\n');
        }

        let reasoning_hits = self.reasoning_re.find_iter(&focus_corpus).count();
        let arch_hits = self.architecture_re.find_iter(&focus_corpus).count();
        let code_hits = self.code_fence_or_sym_re.find_iter(&focus_corpus).count();
        let multi_step_hits = self.multi_step_re.find_iter(&focus_corpus).count();

        let reasoning_feature =
            ((reasoning_hits as f64) * 0.34 + (arch_hits as f64) * 0.22).min(1.35);
        let code_feature = ((code_hits as f64) / 6.0).min(1.15);

        let (tool_horizon, tool_depth_score) =
            estimate_tool_depth(input.tools, multi_step_hits, code_hits);

        let ctx_feature = ((input.estimated_prompt_tokens as f64) / 64_000.0).min(1.10);
        let error_feature = ((input.unresolved_error_count as f64) * 0.35
            + (input.consecutive_retry_count as f64) * 0.48)
            .min(1.40);

        let bullet_or_numbered_constraints = focus_corpus
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                t.starts_with("- ")
                    || t.starts_with("* ")
                    || (t.len() > 3
                        && t.as_bytes()[0].is_ascii_digit()
                        && matches!(t.as_bytes()[1], b'.' | b')'))
            })
            .count();
        let constraint_feature = ((bullet_or_numbered_constraints as f64) / 8.0
            + if input.requires_strict_json_schema {
                0.25
            } else {
                0.0
            })
        .min(1.10);

        let latency_urgency = input.latency_sensitivity.urgency_score();

        let mut contributions = Vec::with_capacity(7);
        let mut logit = self.weights.bias;

        push_contrib(
            &mut contributions,
            &mut logit,
            "reasoning_and_architecture",
            reasoning_feature,
            self.weights.reasoning_keyword_weight,
        );
        push_contrib(
            &mut contributions,
            &mut logit,
            "code_and_diagnostic_density",
            code_feature,
            self.weights.code_and_ast_weight,
        );
        push_contrib(
            &mut contributions,
            &mut logit,
            "tool_orchestration_depth",
            tool_depth_score,
            self.weights.tool_depth_weight,
        );
        push_contrib(
            &mut contributions,
            &mut logit,
            "context_window_scale",
            ctx_feature,
            self.weights.context_length_weight,
        );
        push_contrib(
            &mut contributions,
            &mut logit,
            "error_and_retry_escalation",
            error_feature,
            self.weights.error_recovery_weight,
        );
        push_contrib(
            &mut contributions,
            &mut logit,
            "constraint_and_schema_rigor",
            constraint_feature,
            self.weights.constraint_density_weight,
        );
        // High realtime urgency damps over-routing to slow multi-second CoT models unless errors demand it.
        if error_feature < 0.4 {
            push_contrib(
                &mut contributions,
                &mut logit,
                "realtime_latency_damping",
                latency_urgency,
                -self.weights.latency_urgency_damping,
            );
        }

        let win_prob = sigmoid(logit);
        let reasoning_intensity =
            (0.55 * reasoning_feature + 0.25 * error_feature + 0.20 * code_feature).clamp(0.0, 1.0);
        let complexity_score = win_prob;

        let mut recommended_tier = if win_prob >= self.weights.tau_reasoning
            || (reasoning_intensity >= 0.82
                && input.latency_sensitivity != LatencySensitivity::RealtimeSubSecond)
        {
            ModelTier::Reasoning
        } else if win_prob >= self.weights.tau_frontier {
            ModelTier::Frontier
        } else if win_prob >= self.weights.tau_standard {
            ModelTier::Standard
        } else {
            ModelTier::Fast
        };

        // RealtimeSubSecond caps at Standard unless explicitly retried after an error.
        if input.latency_sensitivity == LatencySensitivity::RealtimeSubSecond
            && input.consecutive_retry_count == 0
            && recommended_tier > ModelTier::Standard
        {
            recommended_tier = ModelTier::Standard;
        }

        QueryClassification {
            recommended_tier,
            strong_model_win_probability: win_prob,
            complexity_score,
            reasoning_intensity,
            tool_depth_score,
            tool_horizon,
            latency_urgency,
            required_modalities,
            requires_tools: !input.tools.is_empty(),
            requires_strict_json_schema: input.requires_strict_json_schema,
            feature_contributions: contributions,
        }
    }
}

fn push_contrib(
    list: &mut Vec<FeatureContribution>,
    logit: &mut f64,
    name: &str,
    raw: f64,
    weight: f64,
) {
    let delta = raw * weight;
    *logit += delta;
    if raw.abs() > 1e-6 {
        list.push(FeatureContribution {
            feature_name: name.to_owned(),
            raw_value: raw,
            logit_delta: delta,
        });
    }
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        let z = (-x).exp();
        1.0 / (1.0 + z)
    } else {
        let z = x.exp();
        z / (1.0 + z)
    }
}

fn detect_required_modalities(messages: &[ContextMessage]) -> BTreeSet<Modality> {
    let mut set = BTreeSet::from([Modality::Text]);
    for msg in messages {
        for part in &msg.parts {
            if let ContentPart::Image { media_type, .. } = part {
                let lower = media_type.to_ascii_lowercase();
                if lower.contains("pdf") {
                    set.insert(Modality::DocumentPdf);
                } else if lower.contains("audio") {
                    set.insert(Modality::Audio);
                } else if lower.contains("video") {
                    set.insert(Modality::Video);
                } else {
                    set.insert(Modality::Vision);
                }
            }
        }
    }
    set
}

fn estimate_tool_depth(
    tools: &[ToolSchemaSpec],
    multi_step_hits: usize,
    code_hits: usize,
) -> (ToolDepthHorizon, f64) {
    if tools.is_empty() {
        return (ToolDepthHorizon::ZeroShotNoTools, 0.0);
    }
    let max_schema_depth = tools
        .iter()
        .map(|t| json_nesting_depth(&t.parameters_schema))
        .max()
        .unwrap_or(1);

    let raw = ((tools.len() as f64) / 14.0) * 0.40
        + ((max_schema_depth as f64) / 6.0) * 0.25
        + ((multi_step_hits as f64) * 0.25)
        + if code_hits > 2 { 0.15 } else { 0.0 };
    let score = raw.clamp(0.05, 1.0);

    let horizon = if score >= 0.72 {
        ToolDepthHorizon::DeepAutonomousLoop
    } else if score >= 0.38 || tools.len() >= 4 {
        ToolDepthHorizon::MultiStepPipeline
    } else {
        ToolDepthHorizon::SingleToolLookup
    };
    (horizon, score)
}

fn json_nesting_depth(v: &Value) -> usize {
    match v {
        Value::Object(map) => {
            1 + map.values().map(json_nesting_depth).max().unwrap_or(0)
        }
        Value::Array(arr) => {
            1 + arr.iter().map(json_nesting_depth).max().unwrap_or(0)
        }
        _ => 0,
    }
}
