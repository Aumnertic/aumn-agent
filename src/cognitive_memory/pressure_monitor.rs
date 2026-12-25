//! Context-Pressure Monitor, Zone Token Accounting, Hysteresis State Machine, EWMA Token
//! Velocity Forecasting, and MemGPT-style System Pressure Warning Injection.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::types::{CognitiveMemoryConfig, current_epoch_ms};

/// Discrete operating regime of the Virtual Context Memory OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureLevel {
    /// Comfortable headroom below `elevated_pressure_ratio`.
    Nominal,
    /// Approaching warning watermark; background compaction may be prepared.
    Elevated,
    /// Above `warning_pressure_ratio`; a MemGPT `[MEMORY PRESSURE WARNING]` alert is injected.
    Warning,
    /// At or above `eviction_trigger_ratio`; automatic page-out & summarization fires.
    EvictionRequired,
    /// Exceeds usable window (`max_context_tokens - generation_headroom_tokens`); emergency page-out required.
    CriticalOverflow,
}

impl PressureLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::Elevated => "elevated",
            Self::Warning => "warning",
            Self::EvictionRequired => "eviction_required",
            Self::CriticalOverflow => "critical_overflow",
        }
    }

    pub fn requires_alert(self) -> bool {
        matches!(
            self,
            Self::Warning | Self::EvictionRequired | Self::CriticalOverflow
        )
    }

    pub fn requires_eviction(self) -> bool {
        matches!(self, Self::EvictionRequired | Self::CriticalOverflow)
    }
}

/// Concrete remediation step recommended to the Memory OS or agent self-edit loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecommendedMemoryAction {
    NoActionNeeded,
    MonitorTokenVelocity,
    ConsolidateCoreBlocksWithRethink,
    FlushKeyFactsBeforeEviction,
    EvictAndSummarizeWorkingPages,
    EmergencyCompactAllZones,
}

/// Fine-grained token occupancy across all six memory budget zones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneTokenUsage {
    pub system_instruction_tokens: usize,
    pub core_blocks_tokens: usize,
    pub summary_buffer_tokens: usize,
    pub resident_pages_tokens: usize,
    pub unpaged_tail_tokens: usize,
    pub generation_headroom_tokens: usize,
}

impl ZoneTokenUsage {
    /// Total prompt tokens consumed before generation output headroom.
    pub fn active_prompt_tokens(&self) -> usize {
        self.system_instruction_tokens
            .saturating_add(self.core_blocks_tokens)
            .saturating_add(self.summary_buffer_tokens)
            .saturating_add(self.resident_pages_tokens)
            .saturating_add(self.unpaged_tail_tokens)
    }

    /// Total working recall tokens (resident virtual pages + unpaged active tail).
    pub fn working_recall_tokens(&self) -> usize {
        self.resident_pages_tokens
            .saturating_add(self.unpaged_tail_tokens)
    }

    /// Total committed context footprint including reserved generation output tokens.
    pub fn total_committed_tokens(&self) -> usize {
        self.active_prompt_tokens()
            .saturating_add(self.generation_headroom_tokens)
    }
}

/// Point-in-time assessment emitted by `ContextPressureMonitor::evaluate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PressureAssessment {
    pub level: PressureLevel,
    pub overall_utilization: f64,
    pub working_recall_utilization: f64,
    pub core_memory_utilization: f64,
    pub summary_buffer_utilization: f64,
    pub usage: ZoneTokenUsage,
    pub usable_prompt_capacity: usize,
    pub free_prompt_tokens: usize,
    pub tokens_to_evict_for_target: usize,
    pub ewma_tokens_per_turn: f64,
    pub estimated_turns_until_eviction: Option<usize>,
    pub recommended_actions: Vec<RecommendedMemoryAction>,
    pub system_alert: Option<MemoryPressureAlert>,
    pub evaluated_at_ms: i64,
}

/// Structured MemGPT-style system warning injected into the prompt when pressure reaches `Warning+`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPressureAlert {
    pub severity: PressureLevel,
    pub headline: String,
    pub prompt_injection: String,
    pub target_tokens_to_reclaim: usize,
}

/// Audit log record emitted whenever `ContextPressureMonitor` transitions between `PressureLevel`s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PressureTransitionEvent {
    pub from_level: PressureLevel,
    pub to_level: PressureLevel,
    pub overall_utilization: f64,
    pub working_recall_utilization: f64,
    pub timestamp_ms: i64,
}

/// Exponentially Weighted Moving Average (EWMA) tracker of per-turn net token growth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenVelocityTracker {
    alpha: f64,
    ewma_delta: f64,
    ewma_variance: f64,
    sample_count: u64,
    recent_deltas: VecDeque<isize>,
    max_window: usize,
}

impl Default for TokenVelocityTracker {
    fn default() -> Self {
        Self::new(0.30, 32)
    }
}

impl TokenVelocityTracker {
    pub fn new(alpha: f64, max_window: usize) -> Self {
        Self {
            alpha: alpha.clamp(0.05, 0.95),
            ewma_delta: 0.0,
            ewma_variance: 0.0,
            sample_count: 0,
            recent_deltas: VecDeque::with_capacity(max_window.max(4)),
            max_window: max_window.max(4),
        }
    }

    /// Observes a single turn's token consumption delta (`> 0` on ingestion, `< 0` on eviction).
    pub fn observe_turn_delta(&mut self, token_delta: isize) {
        if self.recent_deltas.len() >= self.max_window {
            self.recent_deltas.pop_front();
        }
        self.recent_deltas.push_back(token_delta);

        // Only positive ingestion deltas drive forward overflow forecasting
        if token_delta > 0 {
            let x = token_delta as f64;
            if self.sample_count == 0 {
                self.ewma_delta = x;
                self.ewma_variance = 0.0;
            } else {
                let diff = x - self.ewma_delta;
                let incr = self.alpha * diff;
                self.ewma_delta += incr;
                self.ewma_variance = (1.0 - self.alpha) * (self.ewma_variance + diff * incr);
            }
            self.sample_count = self.sample_count.saturating_add(1);
        }
    }

    pub fn ewma_tokens_per_turn(&self) -> f64 {
        self.ewma_delta
    }

    pub fn std_dev_tokens_per_turn(&self) -> f64 {
        self.ewma_variance.max(0.0).sqrt()
    }

    /// Predicts how many turns remain before `remaining_tokens_to_threshold` is exhausted,
    /// using conservative `mean + 0.5 * std_dev` burn rate.
    pub fn forecast_turns_remaining(&self, remaining_tokens_to_threshold: usize) -> Option<usize> {
        if self.sample_count == 0 || self.ewma_delta <= 1.0 {
            return None;
        }
        if remaining_tokens_to_threshold == 0 {
            return Some(0);
        }
        let conservative_rate = (self.ewma_delta + 0.5 * self.std_dev_tokens_per_turn()).max(1.0);
        Some((remaining_tokens_to_threshold as f64 / conservative_rate).floor() as usize)
    }
}

/// Stateful Virtual Context Pressure Monitor with hysteresis bands and zone budget diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextPressureMonitor {
    config: CognitiveMemoryConfig,
    current_level: PressureLevel,
    hysteresis_band: f64,
    velocity: TokenVelocityTracker,
    last_observed_prompt_tokens: Option<usize>,
    transitions: VecDeque<PressureTransitionEvent>,
    max_transition_history: usize,
    total_warnings_emitted: u64,
    total_eviction_triggers: u64,
}

impl ContextPressureMonitor {
    pub fn new(config: CognitiveMemoryConfig) -> Self {
        Self {
            config,
            current_level: PressureLevel::Nominal,
            hysteresis_band: 0.035,
            velocity: TokenVelocityTracker::default(),
            last_observed_prompt_tokens: None,
            transitions: VecDeque::with_capacity(128),
            max_transition_history: 128,
            total_warnings_emitted: 0,
            total_eviction_triggers: 0,
        }
    }

    pub fn current_level(&self) -> PressureLevel {
        self.current_level
    }

    pub fn total_warnings_emitted(&self) -> u64 {
        self.total_warnings_emitted
    }

    pub fn total_eviction_triggers(&self) -> u64 {
        self.total_eviction_triggers
    }

    pub fn transitions(&self) -> &VecDeque<PressureTransitionEvent> {
        &self.transitions
    }

    pub fn velocity_tracker(&self) -> &TokenVelocityTracker {
        &self.velocity
    }

    /// Evaluates current zone token usage, updates EWMA velocity & hysteresis state machine,
    /// computes exact eviction token targets, and constructs a MemGPT system warning when needed.
    pub fn evaluate(&mut self, mut usage: ZoneTokenUsage) -> PressureAssessment {
        if usage.system_instruction_tokens == 0 {
            usage.system_instruction_tokens = self.config.system_instruction_reserve_tokens;
        }
        if usage.generation_headroom_tokens == 0 {
            usage.generation_headroom_tokens = self.config.generation_headroom_tokens;
        }

        let active_prompt = usage.active_prompt_tokens();
        if let Some(prev) = self.last_observed_prompt_tokens {
            let delta = active_prompt as isize - prev as isize;
            if delta != 0 {
                self.velocity.observe_turn_delta(delta);
            }
        } else if active_prompt > usage.system_instruction_tokens {
            let initial_delta = (active_prompt - usage.system_instruction_tokens) as isize;
            self.velocity.observe_turn_delta(initial_delta);
        }
        self.last_observed_prompt_tokens = Some(active_prompt);

        let usable_prompt_capacity = self
            .config
            .max_context_tokens
            .saturating_sub(usage.generation_headroom_tokens)
            .max(1);

        let overall_util = active_prompt as f64 / usable_prompt_capacity as f64;
        let working_util = if self.config.working_recall_budget_tokens == 0 {
            1.0
        } else {
            usage.working_recall_tokens() as f64 / self.config.working_recall_budget_tokens as f64
        };
        let core_util = if self.config.core_memory_budget_tokens == 0 {
            0.0
        } else {
            usage.core_blocks_tokens as f64 / self.config.core_memory_budget_tokens as f64
        };
        let summary_util = if self.config.summary_buffer_budget_tokens == 0 {
            0.0
        } else {
            usage.summary_buffer_tokens as f64 / self.config.summary_buffer_budget_tokens as f64
        };

        // Effective pressure ratio is driven by whichever of overall prompt capacity or
        // working-recall budget is tighter, guaranteeing zone isolation.
        let effective_ratio = overall_util.max(working_util);
        let next_level = self.compute_next_level_with_hysteresis(effective_ratio, overall_util);

        let now = current_epoch_ms();
        if next_level != self.current_level {
            if self.transitions.len() >= self.max_transition_history {
                self.transitions.pop_front();
            }
            self.transitions.push_back(PressureTransitionEvent {
                from_level: self.current_level,
                to_level: next_level,
                overall_utilization: overall_util,
                working_recall_utilization: working_util,
                timestamp_ms: now,
            });
            self.current_level = next_level;
        }

        if next_level.requires_alert() {
            self.total_warnings_emitted = self.total_warnings_emitted.saturating_add(1);
        }
        if next_level.requires_eviction() {
            self.total_eviction_triggers = self.total_eviction_triggers.saturating_add(1);
        }

        let tokens_to_evict = self.compute_eviction_token_target(&usage, usable_prompt_capacity);

        let eviction_threshold_prompt =
            (usable_prompt_capacity as f64 * self.config.eviction_trigger_ratio).floor() as usize;
        let eviction_threshold_working = (self.config.working_recall_budget_tokens as f64
            * self.config.eviction_trigger_ratio)
            .floor() as usize;
        let remaining_prompt = eviction_threshold_prompt.saturating_sub(active_prompt);
        let remaining_working =
            eviction_threshold_working.saturating_sub(usage.working_recall_tokens());
        let tightest_remaining = remaining_prompt.min(remaining_working);
        let forecast = self.velocity.forecast_turns_remaining(tightest_remaining);

        let recommended_actions =
            self.recommend_actions(next_level, core_util, summary_util, forecast);
        let system_alert = if next_level.requires_alert() {
            Some(self.build_memgpt_alert(
                next_level,
                overall_util,
                working_util,
                core_util,
                tokens_to_evict,
                forecast,
            ))
        } else {
            None
        };

        PressureAssessment {
            level: next_level,
            overall_utilization: overall_util,
            working_recall_utilization: working_util,
            core_memory_utilization: core_util,
            summary_buffer_utilization: summary_util,
            usage,
            usable_prompt_capacity,
            free_prompt_tokens: usable_prompt_capacity.saturating_sub(active_prompt),
            tokens_to_evict_for_target: tokens_to_evict,
            ewma_tokens_per_turn: self.velocity.ewma_tokens_per_turn(),
            estimated_turns_until_eviction: forecast,
            recommended_actions,
            system_alert,
            evaluated_at_ms: now,
        }
    }

    fn compute_next_level_with_hysteresis(
        &self,
        effective_ratio: f64,
        overall_util: f64,
    ) -> PressureLevel {
        if overall_util >= 1.0 || effective_ratio >= 1.0 {
            return PressureLevel::CriticalOverflow;
        }

        let up_evict = self.config.eviction_trigger_ratio;
        let up_warn = self.config.warning_pressure_ratio;
        let up_elev = self.config.elevated_pressure_ratio;

        let down_evict = (up_evict - self.hysteresis_band).max(up_warn);
        let down_warn = (up_warn - self.hysteresis_band).max(up_elev);
        let down_elev = (up_elev - self.hysteresis_band).max(0.05);

        // Escalation uses strict upward thresholds; de-escalation requires dropping below deadband
        if effective_ratio >= up_evict {
            return PressureLevel::EvictionRequired;
        }
        if self.current_level >= PressureLevel::EvictionRequired && effective_ratio >= down_evict {
            return PressureLevel::EvictionRequired;
        }

        if effective_ratio >= up_warn {
            return PressureLevel::Warning;
        }
        if self.current_level >= PressureLevel::Warning && effective_ratio >= down_warn {
            return PressureLevel::Warning;
        }

        if effective_ratio >= up_elev {
            return PressureLevel::Elevated;
        }
        if self.current_level >= PressureLevel::Elevated && effective_ratio >= down_elev {
            return PressureLevel::Elevated;
        }

        PressureLevel::Nominal
    }

    fn compute_eviction_token_target(
        &self,
        usage: &ZoneTokenUsage,
        usable_prompt_capacity: usize,
    ) -> usize {
        let target_working = (self.config.working_recall_budget_tokens as f64
            * self.config.post_eviction_target_ratio)
            .floor() as usize;
        let excess_working = usage.working_recall_tokens().saturating_sub(target_working);

        let target_prompt = (usable_prompt_capacity as f64
            * self.config.post_eviction_target_ratio)
            .floor() as usize;
        let excess_prompt = usage.active_prompt_tokens().saturating_sub(target_prompt);

        excess_working.max(excess_prompt)
    }

    fn recommend_actions(
        &self,
        level: PressureLevel,
        core_util: f64,
        summary_util: f64,
        forecast: Option<usize>,
    ) -> Vec<RecommendedMemoryAction> {
        let mut actions = Vec::new();
        if core_util >= 0.85 {
            actions.push(RecommendedMemoryAction::ConsolidateCoreBlocksWithRethink);
        }
        match level {
            PressureLevel::Nominal => {
                if actions.is_empty() {
                    actions.push(RecommendedMemoryAction::NoActionNeeded);
                }
            }
            PressureLevel::Elevated => {
                actions.push(RecommendedMemoryAction::MonitorTokenVelocity);
                if forecast.is_some_and(|turns| turns <= 3) {
                    actions.push(RecommendedMemoryAction::FlushKeyFactsBeforeEviction);
                }
            }
            PressureLevel::Warning => {
                actions.push(RecommendedMemoryAction::FlushKeyFactsBeforeEviction);
            }
            PressureLevel::EvictionRequired => {
                actions.push(RecommendedMemoryAction::EvictAndSummarizeWorkingPages);
                if summary_util >= 0.85 {
                    actions.push(RecommendedMemoryAction::EmergencyCompactAllZones);
                }
            }
            PressureLevel::CriticalOverflow => {
                actions.push(RecommendedMemoryAction::EmergencyCompactAllZones);
                actions.push(RecommendedMemoryAction::EvictAndSummarizeWorkingPages);
            }
        }
        actions
    }

    fn build_memgpt_alert(
        &self,
        level: PressureLevel,
        overall_util: f64,
        working_util: f64,
        core_util: f64,
        tokens_to_evict: usize,
        forecast: Option<usize>,
    ) -> MemoryPressureAlert {
        let headline = format!(
            "[MEMORY PRESSURE {}] Prompt {:.1}% | Working Recall {:.1}% | Core {:.1}%",
            level.as_str().to_ascii_uppercase(),
            overall_util * 100.0,
            working_util * 100.0,
            core_util * 100.0
        );
        let forecast_clause = match forecast {
            Some(0) => "Eviction threshold reached on this turn.".to_owned(),
            Some(turns) => format!("Estimated {turns} turn(s) before automatic page eviction."),
            None => "Automatic eviction armed.".to_owned(),
        };
        let core_clause = if core_util >= 0.82 {
            " Core Memory blocks are also near capacity; invoke `core_memory_rethink` to synthesize and compress redundant block entries."
        } else {
            ""
        };
        let prompt_injection = format!(
            "<system_memory_alert severity=\"{}\">\n{}\n{} Older episodic turns (~{} tokens) will be paged out to Recall/Summary storage. Save durable user/project facts via `core_memory_append` or `core_memory_replace` immediately if not yet persisted.{}\n</system_memory_alert>",
            level.as_str(),
            headline,
            forecast_clause,
            tokens_to_evict,
            core_clause
        );
        MemoryPressureAlert {
            severity: level,
            headline,
            prompt_injection,
            target_tokens_to_reclaim: tokens_to_evict,
        }
    }
}
