use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Single recorded step inside the `OpenHandsLoopBreaker` sliding window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionObservationTrace {
    pub tick: u64,
    pub action_signature: String,
    pub observation_hash: String,
    pub post_state_fingerprint: String,
    pub progress_metric: f64,
}

impl ActionObservationTrace {
    pub fn new(
        tick: u64,
        action_signature: impl Into<String>,
        raw_observation: &str,
        post_state_fingerprint: impl Into<String>,
        progress_metric: f64,
    ) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(raw_observation.trim().as_bytes());
        let digest = hasher.finalize();
        let mut observation_hash = String::with_capacity(32);
        for b in &digest[..16] {
            use std::fmt::Write as _;
            let _ = write!(&mut observation_hash, "{b:02x}");
        }
        Self {
            tick,
            action_signature: action_signature.into(),
            observation_hash,
            post_state_fingerprint: post_state_fingerprint.into(),
            progress_metric,
        }
    }
}

/// Specific pathology detected by `OpenHandsLoopBreaker` (inspired by OpenHands `StuckDetector`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stuck_kind", rename_all = "snake_case")]
pub enum StuckPatternKind {
    /// Identical `(action_signature, observation_hash)` repeated `repeat_count` consecutive times.
    ExactActionObservationRepeat {
        action_signature: String,
        repeat_count: usize,
    },
    /// Period-2 `A -> B -> A -> B` alternating state or action oscillation!
    TwoCycleOscillation {
        action_a: String,
        action_b: String,
    },
    /// Period-3 `A -> B -> C -> A -> B -> C` cyclic loop!
    ThreeCycleOscillation {
        cycle_actions: Vec<String>,
    },
    /// Action diversity collapsed inside sliding window (`dominant_action` >= `ratio_pct`% of window).
    LowEntropyActionSpam {
        dominant_action: String,
        occurrences_in_window: usize,
        window_len: usize,
    },
    /// `progress_metric` failed to improve by `min_progress_epsilon` across `stagnant_ticks` consecutive steps.
    MonotonicProgressStagnation {
        stagnant_ticks: usize,
    },
}

/// Graduated recovery ladder triggered when a stuck or oscillating loop is detected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "intervention", rename_all = "snake_case")]
pub enum LoopIntervention {
    ContinueNormal,
    /// Level 1: Inject an explicit anti-loop diagnostic warning + block the repeated action for 1 step.
    InjectSteeringHint {
        pattern: StuckPatternKind,
        hint_message: String,
    },
    /// Level 2: Temporarily blacklist the oscillating action(s) and widen beam diversity penalty.
    PerturbBeamAndBlacklistActions {
        pattern: StuckPatternKind,
        blacklisted_actions: Vec<String>,
    },
    /// Level 3: Force an immediate Reflexion failure synthesis + MCTS deliberative replan.
    ForceReflexionAndMctsReplan {
        pattern: StuckPatternKind,
        escalation_count: usize,
    },
    /// Level 4: Unbreakable loop persists after MCTS replanning — checkpoint and quarantine for human review.
    HardQuarantineStop {
        pattern: StuckPatternKind,
        reason: String,
    },
}

/// Threshold configuration governing OpenHands-style stuck, oscillation, and stagnation detection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoopBreakerConfig {
    pub history_window_size: usize,
    pub consecutive_repeat_threshold: usize,
    pub detect_period_2_oscillation: bool,
    pub detect_period_3_oscillation: bool,
    pub spam_window_len: usize,
    pub spam_dominance_threshold: usize,
    pub max_stagnant_ticks: usize,
    pub min_progress_epsilon: f64,
    pub max_interventions_before_quarantine: usize,
}

impl Default for LoopBreakerConfig {
    fn default() -> Self {
        Self {
            history_window_size: 24,
            consecutive_repeat_threshold: 3,
            detect_period_2_oscillation: true,
            detect_period_3_oscillation: true,
            spam_window_len: 8,
            spam_dominance_threshold: 6,
            max_stagnant_ticks: 10,
            min_progress_epsilon: 1e-4,
            max_interventions_before_quarantine: 4,
        }
    }
}

/// OpenHands-style loop, `A-B-A-B` oscillation, and stagnation detector with a 4-tier recovery ladder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenHandsLoopBreaker {
    pub config: LoopBreakerConfig,
    window: Vec<ActionObservationTrace>,
    intervention_strikes: usize,
    best_progress_seen: f64,
    ticks_since_progress_gain: usize,
}

impl Default for OpenHandsLoopBreaker {
    fn default() -> Self {
        Self::new(LoopBreakerConfig::default())
    }
}

impl OpenHandsLoopBreaker {
    pub fn new(config: LoopBreakerConfig) -> Self {
        Self {
            config,
            window: Vec::new(),
            intervention_strikes: 0,
            best_progress_seen: 0.0,
            ticks_since_progress_gain: 0,
        }
    }

    pub fn intervention_strikes(&self) -> usize {
        self.intervention_strikes
    }

    pub fn history(&self) -> &[ActionObservationTrace] {
        &self.window
    }

    pub fn reset_strikes_on_milestone(&mut self) {
        self.intervention_strikes = 0;
        self.ticks_since_progress_gain = 0;
    }

    /// Appends `trace`, scans all 5 stuck/oscillation detectors, and escalates through the
    /// 4-tier graduated recovery ladder if a loop is active. Executed progress resets strikes!
    pub fn observe_step(&mut self, trace: ActionObservationTrace) -> LoopIntervention {
        if trace.progress_metric > self.best_progress_seen + self.config.min_progress_epsilon {
            self.best_progress_seen = trace.progress_metric;
            self.ticks_since_progress_gain = 0;
            // Meaningful forward progress decays accumulated loop strikes.
            self.intervention_strikes = self.intervention_strikes.saturating_sub(1);
        } else {
            self.ticks_since_progress_gain += 1;
        }

        if self.window.len() >= self.config.history_window_size.max(6) {
            self.window.remove(0);
        }
        self.window.push(trace);

        let Some(detected) = self.detect_pathology() else {
            return LoopIntervention::ContinueNormal;
        };

        self.intervention_strikes += 1;
        self.escalate_intervention(detected)
    }

    pub fn detect_pathology(&self) -> Option<StuckPatternKind> {
        let n = self.window.len();
        if n < 3 {
            return None;
        }

        // 1. Exact consecutive `(action_signature, observation_hash)` or `(action_signature, state_fp)` repeat.
        let rep_thresh = self.config.consecutive_repeat_threshold.max(2);
        if n >= rep_thresh {
            let tail = &self.window[n - 1];
            let streak = self
                .window
                .iter()
                .rev()
                .take_while(|t| {
                    t.action_signature == tail.action_signature
                        && (t.observation_hash == tail.observation_hash
                            || t.post_state_fingerprint == tail.post_state_fingerprint)
                })
                .count();
            if streak >= rep_thresh {
                return Some(StuckPatternKind::ExactActionObservationRepeat {
                    action_signature: tail.action_signature.clone(),
                    repeat_count: streak,
                });
            }
        }

        // 2. Period-2 oscillation (`A -> B -> A -> B`) on action signatures or state fingerprints!
        if self.config.detect_period_2_oscillation && n >= 4 {
            let s = &self.window[n - 4..n];
            let actions_ab = s[0].action_signature != s[1].action_signature
                && s[0].action_signature == s[2].action_signature
                && s[1].action_signature == s[3].action_signature;
            let states_ab = s[0].post_state_fingerprint != s[1].post_state_fingerprint
                && s[0].post_state_fingerprint == s[2].post_state_fingerprint
                && s[1].post_state_fingerprint == s[3].post_state_fingerprint;

            if actions_ab || states_ab {
                return Some(StuckPatternKind::TwoCycleOscillation {
                    action_a: s[0].action_signature.clone(),
                    action_b: s[1].action_signature.clone(),
                });
            }
        }

        // 3. Period-3 cycle (`A -> B -> C -> A -> B -> C`)!
        if self.config.detect_period_3_oscillation && n >= 6 {
            let s = &self.window[n - 6..n];
            let distinct_first_three = s[0].action_signature != s[1].action_signature
                || s[1].action_signature != s[2].action_signature;
            let cycle_3 = distinct_first_three
                && s[0].action_signature == s[3].action_signature
                && s[1].action_signature == s[4].action_signature
                && s[2].action_signature == s[5].action_signature;
            if cycle_3 {
                return Some(StuckPatternKind::ThreeCycleOscillation {
                    cycle_actions: vec![
                        s[0].action_signature.clone(),
                        s[1].action_signature.clone(),
                        s[2].action_signature.clone(),
                    ],
                });
            }
        }

        // 4. Low-entropy action spam within `spam_window_len` (when progress is stalled).
        let spam_w = self.config.spam_window_len.max(4);
        if n >= spam_w && self.ticks_since_progress_gain >= 3 {
            let slice = &self.window[n - spam_w..n];
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for item in slice {
                *counts.entry(item.action_signature.as_str()).or_insert(0) += 1;
            }
            if let Some((dom_act, count)) = counts.into_iter().max_by_key(|(_, c)| *c)
                && count >= self.config.spam_dominance_threshold
            {
                return Some(StuckPatternKind::LowEntropyActionSpam {
                    dominant_action: dom_act.to_string(),
                    occurrences_in_window: count,
                    window_len: spam_w,
                });
            }
        }

        // 5. Monotonic progress stagnation across `max_stagnant_ticks` consecutive steps.
        if self.ticks_since_progress_gain >= self.config.max_stagnant_ticks {
            return Some(StuckPatternKind::MonotonicProgressStagnation {
                stagnant_ticks: self.ticks_since_progress_gain,
            });
        }

        None
    }

    fn escalate_intervention(&self, pattern: StuckPatternKind) -> LoopIntervention {
        if self.intervention_strikes >= self.config.max_interventions_before_quarantine {
            return LoopIntervention::HardQuarantineStop {
                reason: format!(
                    "loop breaker reached {} strikes without progress recovery",
                    self.intervention_strikes
                ),
                pattern,
            };
        }

        match self.intervention_strikes {
            1 => {
                let hint = format!(
                    "Loop detected ({pattern:?}). Do NOT repeat the same action with identical arguments; inspect preconditions or switch strategy."
                );
                LoopIntervention::InjectSteeringHint {
                    pattern,
                    hint_message: hint,
                }
            }
            2 => {
                let blacklisted = match &pattern {
                    StuckPatternKind::ExactActionObservationRepeat {
                        action_signature, ..
                    } => vec![action_signature.clone()],
                    StuckPatternKind::TwoCycleOscillation { action_a, action_b } => {
                        vec![action_a.clone(), action_b.clone()]
                    }
                    StuckPatternKind::ThreeCycleOscillation { cycle_actions } => {
                        cycle_actions.clone()
                    }
                    StuckPatternKind::LowEntropyActionSpam {
                        dominant_action, ..
                    } => vec![dominant_action.clone()],
                    StuckPatternKind::MonotonicProgressStagnation { .. } => {
                        self.window
                            .last()
                            .map(|t| vec![t.action_signature.clone()])
                            .unwrap_or_default()
                    }
                };
                LoopIntervention::PerturbBeamAndBlacklistActions {
                    pattern,
                    blacklisted_actions: blacklisted,
                }
            }
            _ => LoopIntervention::ForceReflexionAndMctsReplan {
                pattern,
                escalation_count: self.intervention_strikes,
            },
        }
    }
}
