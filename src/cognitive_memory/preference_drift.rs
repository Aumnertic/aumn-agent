//! User Preference Drift Tracker & Adaptive Persona Calibration Engine:
//! Tracks multi-axis user preference signals with dual-horizon EWMA (`fast_ewma` vs `slow_ewma`)
//! and two-sided Page-Hinkley / CUSUM change-point detection, generating adaptive Core Memory
//! `persona` / `human` block calibrations when a confirmed preference regime shift occurs.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use super::core_blocks::CoreMemoryBank;
use super::edit_journal::CoreEditJournal;
use super::recall_log::{RecallEntry, RecallRole};
use super::types::{CognitiveMemoryError, current_epoch_ms};

/// Behavioral or stylistic preference dimension monitored across user interactions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceDimension {
    /// `-1.0` = terse/concise, `+1.0` = comprehensive/detailed explanations.
    VerbosityDetail,
    /// `-1.0` = ask before acting, `+1.0` = high proactive autonomy.
    ProactiveAutonomy,
    /// `-1.0` = minimal comments / idiomatic code only, `+1.0` = rich inline architectural rationale.
    CodeDocumentationDensity,
    /// `-1.0` = English-primary responses, `+1.0` = Chinese/CJK-primary responses.
    CjkLanguageAffinity,
    /// `-1.0` = rapid pragmatic prototyping, `+1.0` = strict formal type-safety & exhaustive verification.
    TypeRigourAndVerification,
    /// Arbitrary domain-specific preference axis.
    Custom(String),
}

impl PreferenceDimension {
    pub fn as_key(&self) -> &str {
        match self {
            Self::VerbosityDetail => "verbosity_detail",
            Self::ProactiveAutonomy => "proactive_autonomy",
            Self::CodeDocumentationDensity => "code_documentation_density",
            Self::CjkLanguageAffinity => "cjk_language_affinity",
            Self::TypeRigourAndVerification => "type_rigour_and_verification",
            Self::Custom(name) => name.as_str(),
        }
    }

    pub fn describe_pole(&self, score: f64) -> String {
        match self {
            Self::VerbosityDetail => {
                if score <= -0.25 {
                    "concise, direct answers without boilerplate".to_owned()
                } else if score >= 0.25 {
                    "thorough, step-by-step architectural explanations".to_owned()
                } else {
                    "balanced response length".to_owned()
                }
            }
            Self::ProactiveAutonomy => {
                if score <= -0.25 {
                    "confirm plans before making broad mutations".to_owned()
                } else if score >= 0.25 {
                    "execute end-to-end autonomously without unnecessary prompts".to_owned()
                } else {
                    "moderate collaborative autonomy".to_owned()
                }
            }
            Self::CodeDocumentationDensity => {
                if score <= -0.25 {
                    "minimalist self-documenting code comments".to_owned()
                } else if score >= 0.25 {
                    "thorough docstrings and non-obvious design comments".to_owned()
                } else {
                    "standard idiomatic Rust doc comments".to_owned()
                }
            }
            Self::CjkLanguageAffinity => {
                if score >= 0.30 {
                    "respond primarily in Chinese (CJK) with precise technical terms".to_owned()
                } else if score <= -0.30 {
                    "respond primarily in English".to_owned()
                } else {
                    "bilingual English/Chinese technical communication".to_owned()
                }
            }
            Self::TypeRigourAndVerification => {
                if score >= 0.25 {
                    "strict typed invariants, zero unsafe, and comprehensive test verification"
                        .to_owned()
                } else {
                    "pragmatic iterative delivery".to_owned()
                }
            }
            Self::Custom(axis) => format!("{axis}: {score:+.2}"),
        }
    }
}

/// Single observed preference signal extracted from a user turn or explicit feedback event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreferenceObservation {
    pub dimension: PreferenceDimension,
    /// Normalized polarity value in `[-1.0, +1.0]`.
    pub value: f64,
    /// Observation confidence/weight in `(0.0, 1.0]`.
    pub weight: f64,
    pub timestamp_ms: i64,
    pub source_excerpt: String,
}

/// Statistical drift state of a monitored preference dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftStatus {
    /// Insufficient observations to establish a baseline.
    ColdStart,
    /// Fast and slow EWMAs agree and CUSUM accumulators remain below threshold.
    StableBaseline,
    /// Fast EWMA is diverging from slow EWMA (`|fast - slow| >= emerging_gap`).
    EmergingTrend,
    /// Two-sided CUSUM exceeded decision threshold `h`: confirmed preference regime shift!
    ConfirmedRegimeShift,
}

/// Per-dimension statistical state combining dual-timescale EWMA and two-sided CUSUM accumulators.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxisDriftState {
    pub dimension: PreferenceDimension,
    pub observation_count: u64,
    pub fast_ewma: f64,
    pub slow_ewma: f64,
    pub cusum_pos: f64,
    pub cusum_neg: f64,
    pub last_regime_anchor: f64,
    pub regime_shift_count: u32,
    pub status: DriftStatus,
    pub last_updated_ms: i64,
    pub recent_samples: VecDeque<(i64, f64)>,
}

/// Actionable persona calibration emitted when a dimension crosses into `ConfirmedRegimeShift`
/// or establishes a strong initial preference profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersonaCalibrationEvent {
    pub dimension: PreferenceDimension,
    pub previous_anchor: f64,
    pub new_score: f64,
    pub status: DriftStatus,
    pub directive_line: String,
    pub detected_at_ms: i64,
}

/// Hyperparameters for dual-EWMA + two-sided CUSUM preference drift detection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreferenceDriftConfig {
    pub fast_alpha: f64,
    pub slow_alpha: f64,
    /// Allowable slack `delta` in two-sided CUSUM (`S+ = max(0, S+ + (x - mu0 - delta))`).
    pub cusum_slack_delta: f64,
    /// Decision threshold `h` triggering a `ConfirmedRegimeShift` and CUSUM reset.
    pub cusum_threshold_h: f64,
    /// Fast-vs-slow EWMA divergence signaling `EmergingTrend`.
    pub emerging_ewma_gap: f64,
    pub min_observations_for_baseline: u64,
}

impl Default for PreferenceDriftConfig {
    fn default() -> Self {
        Self {
            fast_alpha: 0.38,
            slow_alpha: 0.08,
            cusum_slack_delta: 0.18,
            cusum_threshold_h: 0.85,
            emerging_ewma_gap: 0.30,
            min_observations_for_baseline: 3,
        }
    }
}

/// Tracks evolving user preferences across sessions, detects regime shifts via CUSUM, and
/// synthesizes adaptive `persona` Core Memory directives.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreferenceDriftTracker {
    config: PreferenceDriftConfig,
    axes: BTreeMap<PreferenceDimension, AxisDriftState>,
    calibration_log: Vec<PersonaCalibrationEvent>,
}

impl Default for PreferenceDriftTracker {
    fn default() -> Self {
        Self::new(PreferenceDriftConfig::default())
    }
}

impl PreferenceDriftTracker {
    pub fn new(config: PreferenceDriftConfig) -> Self {
        Self {
            config,
            axes: BTreeMap::new(),
            calibration_log: Vec::new(),
        }
    }

    pub fn axis_state(&self, dim: &PreferenceDimension) -> Option<&AxisDriftState> {
        self.axes.get(dim)
    }

    pub fn list_axes(&self) -> Vec<&AxisDriftState> {
        self.axes.values().collect()
    }

    pub fn calibration_log(&self) -> &[PersonaCalibrationEvent] {
        &self.calibration_log
    }

    /// Extracts implicit and explicit preference signals from an episodic `RecallEntry` (User turns)
    /// and feeds them into the drift detector.
    pub fn ingest_recall_turn(&mut self, entry: &RecallEntry) -> Vec<PersonaCalibrationEvent> {
        if entry.role != RecallRole::User {
            return Vec::new();
        }
        let signals = extract_preference_signals_from_text(&entry.content, entry.timestamp_ms);
        let mut events = Vec::new();
        for obs in signals {
            if let Some(ev) = self.record_observation(obs) {
                events.push(ev);
            }
        }
        events
    }

    /// Feeds a single `PreferenceObservation` into the dimension's dual-EWMA + two-sided CUSUM filter.
    pub fn record_observation(
        &mut self,
        obs: PreferenceObservation,
    ) -> Option<PersonaCalibrationEvent> {
        let x = obs.value.clamp(-1.0, 1.0);
        let w = obs.weight.clamp(0.1, 1.0);
        let eff_fast = (self.config.fast_alpha * w).clamp(0.05, 0.95);
        let eff_slow = (self.config.slow_alpha * w).clamp(0.01, 0.50);

        let state = self
            .axes
            .entry(obs.dimension.clone())
            .or_insert_with(|| AxisDriftState {
                dimension: obs.dimension.clone(),
                observation_count: 0,
                fast_ewma: x,
                slow_ewma: x,
                cusum_pos: 0.0,
                cusum_neg: 0.0,
                last_regime_anchor: x,
                regime_shift_count: 0,
                status: DriftStatus::ColdStart,
                last_updated_ms: obs.timestamp_ms,
                recent_samples: VecDeque::with_capacity(24),
            });

        state.observation_count = state.observation_count.saturating_add(1);
        state.last_updated_ms = state.last_updated_ms.max(obs.timestamp_ms);
        if state.recent_samples.len() >= 24 {
            state.recent_samples.pop_front();
        }
        state.recent_samples.push_back((obs.timestamp_ms, x));

        if state.observation_count == 1 {
            return None;
        }

        let prev_anchor = state.last_regime_anchor;
        state.fast_ewma = (1.0 - eff_fast) * state.fast_ewma + eff_fast * x;
        state.slow_ewma = (1.0 - eff_slow) * state.slow_ewma + eff_slow * x;

        // Two-sided CUSUM relative to `last_regime_anchor`
        let residual = x - state.last_regime_anchor;
        state.cusum_pos = (state.cusum_pos + w * (residual - self.config.cusum_slack_delta)).max(0.0);
        state.cusum_neg = (state.cusum_neg + w * (-residual - self.config.cusum_slack_delta)).max(0.0);

        if state.observation_count < self.config.min_observations_for_baseline {
            state.last_regime_anchor = state.fast_ewma;
            state.status = DriftStatus::ColdStart;
            return None;
        }

        if state.cusum_pos >= self.config.cusum_threshold_h
            || state.cusum_neg >= self.config.cusum_threshold_h
        {
            state.status = DriftStatus::ConfirmedRegimeShift;
            state.regime_shift_count = state.regime_shift_count.saturating_add(1);
            state.last_regime_anchor = state.fast_ewma;
            state.slow_ewma = 0.5 * state.slow_ewma + 0.5 * state.fast_ewma;
            state.cusum_pos = 0.0;
            state.cusum_neg = 0.0;

            let directive = format!(
                "Learned preference ({}): {}",
                state.dimension.as_key(),
                state.dimension.describe_pole(state.fast_ewma)
            );
            let ev = PersonaCalibrationEvent {
                dimension: state.dimension.clone(),
                previous_anchor: prev_anchor,
                new_score: state.fast_ewma,
                status: DriftStatus::ConfirmedRegimeShift,
                directive_line: directive,
                detected_at_ms: obs.timestamp_ms,
            };
            self.calibration_log.push(ev.clone());
            return Some(ev);
        }

        if (state.fast_ewma - state.slow_ewma).abs() >= self.config.emerging_ewma_gap {
            state.status = DriftStatus::EmergingTrend;
        } else {
            state.status = DriftStatus::StableBaseline;
        }
        None
    }

    /// Synthesizes all active non-neutral preference axes (`|fast_ewma| >= 0.25`) into a compact
    /// `[Adaptive Persona Calibration]` section inside the `persona` Core Memory block.
    pub fn apply_calibration_to_core_memory(
        &self,
        core_bank: &mut CoreMemoryBank,
        edit_journal: Option<&mut CoreEditJournal>,
    ) -> Result<bool, CognitiveMemoryError> {
        let active_directives: Vec<String> = self
            .axes
            .values()
            .filter(|s| {
                s.observation_count >= self.config.min_observations_for_baseline
                    && s.fast_ewma.abs() >= 0.25
            })
            .map(|s| {
                format!(
                    "- {}: {} (score {:+.2})",
                    s.dimension.as_key(),
                    s.dimension.describe_pole(s.fast_ewma),
                    s.fast_ewma
                )
            })
            .collect();

        if active_directives.is_empty() {
            return Ok(false);
        }

        let Ok(persona_block) = core_bank.get_block("persona") else {
            return Ok(false);
        };
        if persona_block.read_only {
            return Ok(false);
        }

        let marker = "[Adaptive Persona Calibration]";
        let base_prefix = match persona_block.value.find(marker) {
            Some(idx) => persona_block.value[..idx].trim_end().to_owned(),
            None => persona_block.value.trim_end().to_owned(),
        };

        let calibrated_section = format!("{marker}\n{}", active_directives.join("\n"));
        let candidate = if base_prefix.is_empty() {
            calibrated_section
        } else {
            format!("{base_prefix}\n\n{calibrated_section}")
        };

        if candidate == persona_block.value {
            return Ok(false);
        }

        core_bank.core_memory_rethink(
            "persona",
            &candidate,
            &format!(
                "Sleep-cycle persona calibration at {}",
                current_epoch_ms()
            ),
            None,
            edit_journal,
        )?;
        Ok(true)
    }
}

/// Extracts multilingual user preference signals from conversational directives and feedback.
pub fn extract_preference_signals_from_text(
    text: &str,
    timestamp_ms: i64,
) -> Vec<PreferenceObservation> {
    let lower = text.to_lowercase();
    let excerpt = text.chars().take(72).collect::<String>();
    let mut out = Vec::new();

    // 1. Verbosity / Conciseness signals
    if [
        "be concise",
        "keep it brief",
        "too verbose",
        "short answer",
        "tl;dr",
        "简洁",
        "简短",
        "不要啰嗦",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        out.push(PreferenceObservation {
            dimension: PreferenceDimension::VerbosityDetail,
            value: -0.90,
            weight: 0.90,
            timestamp_ms,
            source_excerpt: excerpt.clone(),
        });
    } else if [
        "explain in detail",
        "comprehensive",
        "deep dive",
        "step by step",
        "详细解释",
        "深入分析",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        out.push(PreferenceObservation {
            dimension: PreferenceDimension::VerbosityDetail,
            value: 0.90,
            weight: 0.90,
            timestamp_ms,
            source_excerpt: excerpt.clone(),
        });
    }

    // 2. Autonomy signals
    if [
        "don't ask",
        "just execute",
        "work autonomously",
        "proceed directly",
        "直接执行",
        "无需确认",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        out.push(PreferenceObservation {
            dimension: PreferenceDimension::ProactiveAutonomy,
            value: 0.92,
            weight: 0.95,
            timestamp_ms,
            source_excerpt: excerpt.clone(),
        });
    } else if ["ask me first", "confirm before", "wait for approval", "先确认", "问过我"]
        .iter()
        .any(|p| lower.contains(p))
    {
        out.push(PreferenceObservation {
            dimension: PreferenceDimension::ProactiveAutonomy,
            value: -0.90,
            weight: 0.95,
            timestamp_ms,
            source_excerpt: excerpt.clone(),
        });
    }

    // 3. Language affinity (explicit directive or CJK script ratio)
    if lower.contains("用中文") || lower.contains("in chinese") {
        out.push(PreferenceObservation {
            dimension: PreferenceDimension::CjkLanguageAffinity,
            value: 0.95,
            weight: 0.95,
            timestamp_ms,
            source_excerpt: excerpt.clone(),
        });
    } else if lower.contains("in english") || lower.contains("用英文") {
        out.push(PreferenceObservation {
            dimension: PreferenceDimension::CjkLanguageAffinity,
            value: -0.95,
            weight: 0.95,
            timestamp_ms,
            source_excerpt: excerpt.clone(),
        });
    } else {
        let total_alpha: usize = text.chars().filter(|c| !c.is_whitespace()).count();
        if total_alpha >= 8 {
            let cjk_cnt = text
                .chars()
                .filter(|&c| super::types::is_cjk_or_kana_or_hangul(c))
                .count();
            let ratio = cjk_cnt as f64 / (total_alpha as f64);
            if ratio >= 0.45 {
                out.push(PreferenceObservation {
                    dimension: PreferenceDimension::CjkLanguageAffinity,
                    value: 0.70,
                    weight: 0.45,
                    timestamp_ms,
                    source_excerpt: excerpt.clone(),
                });
            } else if cjk_cnt == 0 {
                out.push(PreferenceObservation {
                    dimension: PreferenceDimension::CjkLanguageAffinity,
                    value: -0.55,
                    weight: 0.30,
                    timestamp_ms,
                    source_excerpt: excerpt.clone(),
                });
            }
        }
    }

    // 4. Type rigour & verification signals
    if [
        "100% safe",
        "no unsafe",
        "unit test",
        "strict types",
        "zero warnings",
        "类型安全",
        "完整测试",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        out.push(PreferenceObservation {
            dimension: PreferenceDimension::TypeRigourAndVerification,
            value: 0.88,
            weight: 0.80,
            timestamp_ms,
            source_excerpt: excerpt,
        });
    }

    out
}
