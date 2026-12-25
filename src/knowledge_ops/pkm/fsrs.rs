//! Full FSRS-5 & SM-2 Spaced-Repetition Memory Engine.
//!
//! Implements the complete 19-parameter Free Spaced Repetition Scheduler v5
//! (FSRS-5) alongside classic SuperMemo-2 (SM-2) and SM-2 -> FSRS-5 state
//! migration:
//! - Power-law forgetting curve: `R(t, S) = (1 + (19/81) * (t / S))^(-0.5)`
//! - Initial stability `S_0(G)` and initial difficulty `D_0(G)` (`w_4 - exp(w_5*(G-1)) + 1`)
//! - Linear-damped difficulty update with mean reversion toward `D_0(Easy)`
//! - Recall stability growth `S'_r(D, S, R, G)` with Hard penalty `w_15` & Easy bonus `w_16`
//! - Post-lapse forget stability `S'_f(D, S, R)` capped at pre-lapse `S`
//! - Short-term same-day review stability `S_short(S, G) = S * exp(w_17 * (G - 3 + w_18))`
//! - Target-retention optimal interval solver & probabilistic log-loss / Brier evaluator.

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{KnowledgeOpsError, KnowledgeOpsResult};

const FSRS_DECAY: f64 = -0.5;
const FSRS_FACTOR: f64 = 19.0 / 81.0; // 0.9^(-1 / -0.5) - 1 = 100/81 - 1 = 19/81

/// Canonical 4-button user recall grade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ReviewRating {
    Again = 1,
    Hard = 2,
    Good = 3,
    Easy = 4,
}

impl ReviewRating {
    pub fn as_f64(self) -> f64 {
        (self as u8) as f64
    }

    pub fn is_successful_recall(self) -> bool {
        !matches!(self, Self::Again)
    }
}

/// Lifecycle learning phase of a flashcard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardPhase {
    New,
    Learning,
    Review,
    Relearning,
}

/// Latent DSR (Difficulty-Stability) memory state in FSRS-5.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MemoryState {
    /// Days required for retrievability `R` to decay from `100%` to `90%`.
    pub stability: f64,
    /// Intrinsic item complexity bounded in `[1.0, 10.0]`.
    pub difficulty: f64,
}

/// Persistent FSRS-5 scheduling state for a single flashcard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsrsCardState {
    pub card_id: String,
    pub phase: CardPhase,
    pub memory: Option<MemoryState>,
    pub scheduled_interval_days: f64,
    pub due_epoch_days: f64,
    pub last_review_epoch_days: Option<f64>,
    pub reps: u32,
    pub lapses: u32,
}

impl FsrsCardState {
    pub fn new_unseen(card_id: impl Into<String>, created_epoch_days: f64) -> Self {
        Self {
            card_id: card_id.into(),
            phase: CardPhase::New,
            memory: None,
            scheduled_interval_days: 0.0,
            due_epoch_days: created_epoch_days,
            last_review_epoch_days: None,
            reps: 0,
            lapses: 0,
        }
    }
}

/// Preview of resulting `FsrsCardState` across all four grade choices (`Again`..`Easy`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NextStatesPreview {
    pub again: FsrsCardState,
    pub hard: FsrsCardState,
    pub good: FsrsCardState,
    pub easy: FsrsCardState,
}

impl NextStatesPreview {
    pub fn for_rating(&self, rating: ReviewRating) -> &FsrsCardState {
        match rating {
            ReviewRating::Again => &self.again,
            ReviewRating::Hard => &self.hard,
            ReviewRating::Good => &self.good,
            ReviewRating::Easy => &self.easy,
        }
    }
}

/// Immutable review telemetry entry for FSRS calibration and analytics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewLogEntry {
    pub card_id: String,
    pub review_epoch_days: f64,
    pub rating: ReviewRating,
    pub phase_before: CardPhase,
    pub elapsed_days: f64,
    pub predicted_retrievability: f64,
    pub stability_after: f64,
    pub difficulty_after: f64,
    pub next_interval_days: f64,
}

/// FSRS-5 19-weight parameter vector and retention policy configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fsrs5Parameters {
    /// Canonical FSRS-5 default weights `w[0..19]`.
    pub w: [f64; 19],
    /// Desired target recall probability at review due date (typically `0.90`).
    pub request_retention: f64,
    /// Hard upper bound on scheduled interval in days (e.g., `36500.0`).
    pub maximum_interval_days: f64,
}

impl Default for Fsrs5Parameters {
    fn default() -> Self {
        Self {
            // Standard FSRS-5 benchmark weights optimized on millions of Anki review logs
            w: [
                0.40255, 1.18385, 3.17300, 15.69105, 7.19490, 0.53450, 1.46040, 0.00460, 1.54575,
                0.11920, 1.01925, 1.93950, 0.11000, 0.29605, 2.26980, 0.23150, 2.98980, 0.51655,
                0.66210,
            ],
            request_retention: 0.90,
            maximum_interval_days: 36_500.0,
        }
    }
}

impl Fsrs5Parameters {
    pub fn validate(&self) -> KnowledgeOpsResult<()> {
        if !(0.70..=0.99).contains(&self.request_retention) {
            return Err(KnowledgeOpsError::InvalidConfig {
                field: "request_retention",
                reason: "must lie in [0.70, 0.99]".to_string(),
            });
        }
        if self.maximum_interval_days < 1.0 {
            return Err(KnowledgeOpsError::InvalidConfig {
                field: "maximum_interval_days",
                reason: "must be >= 1.0".to_string(),
            });
        }
        for i in 0..4 {
            if self.w[i] <= 0.0 {
                return Err(KnowledgeOpsError::InvalidConfig {
                    field: "w[0..4]",
                    reason: "initial stability weights must be strictly positive".to_string(),
                });
            }
        }
        Ok(())
    }
}

/// FSRS-5 spaced-repetition scheduler and probabilistic evaluator.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Fsrs5Scheduler {
    pub params: Fsrs5Parameters,
}

impl Fsrs5Scheduler {
    pub fn new(params: Fsrs5Parameters) -> KnowledgeOpsResult<Self> {
        params.validate()?;
        Ok(Self { params })
    }

    /// Power-law forgetting curve: probability of recall after `elapsed_days` given `stability`.
    pub fn retrievability(&self, elapsed_days: f64, stability: f64) -> f64 {
        if stability <= 1e-6 {
            return 0.0;
        }
        let t = elapsed_days.max(0.0);
        (1.0 + FSRS_FACTOR * (t / stability))
            .powf(FSRS_DECAY)
            .clamp(0.0, 1.0)
    }

    /// Computes current retrievability of `card` at `now_epoch_days`.
    pub fn current_card_retrievability(&self, card: &FsrsCardState, now_epoch_days: f64) -> f64 {
        match (card.memory, card.last_review_epoch_days) {
            (Some(mem), Some(last)) => self.retrievability((now_epoch_days - last).max(0.0), mem.stability),
            _ => 0.0,
        }
    }

    /// Solves `R(I, S) = request_retention` for optimal next interval `I` in days.
    pub fn next_interval_days(&self, stability: f64) -> f64 {
        let r = self.params.request_retention;
        let raw = (stability / FSRS_FACTOR) * (r.powf(1.0 / FSRS_DECAY) - 1.0);
        raw.round().clamp(1.0, self.params.maximum_interval_days)
    }

    /// Previews next states across all 4 rating options at `now_epoch_days`.
    pub fn preview_next_states(
        &self,
        card: &FsrsCardState,
        now_epoch_days: f64,
    ) -> NextStatesPreview {
        NextStatesPreview {
            again: self.apply_review(card, ReviewRating::Again, now_epoch_days).0,
            hard: self.apply_review(card, ReviewRating::Hard, now_epoch_days).0,
            good: self.apply_review(card, ReviewRating::Good, now_epoch_days).0,
            easy: self.apply_review(card, ReviewRating::Easy, now_epoch_days).0,
        }
    }

    /// Applies `rating` to `card` at `now_epoch_days`, returning `(updated_card, review_log)`.
    pub fn apply_review(
        &self,
        card: &FsrsCardState,
        rating: ReviewRating,
        now_epoch_days: f64,
    ) -> (FsrsCardState, ReviewLogEntry) {
        let elapsed_days = card
            .last_review_epoch_days
            .map(|last| (now_epoch_days - last).max(0.0))
            .unwrap_or(0.0);

        let (new_mem, new_phase, predicted_r, add_lapse) = match card.memory {
            None => {
                // First-ever review of an unseen card
                let s0 = self.init_stability(rating);
                let d0 = self.init_difficulty(rating);
                let phase = match rating {
                    ReviewRating::Again | ReviewRating::Hard => CardPhase::Learning,
                    ReviewRating::Good | ReviewRating::Easy => CardPhase::Review,
                };
                (
                    MemoryState {
                        stability: s0,
                        difficulty: d0,
                    },
                    phase,
                    0.0,
                    false,
                )
            }
            Some(prev) if elapsed_days < 1.0 => {
                // Short-term same-day review update (FSRS-5 w_17, w_18)
                let r = self.retrievability(elapsed_days, prev.stability);
                let s_short = self.short_term_stability(prev.stability, rating);
                let d_next = self.next_difficulty(prev.difficulty, rating);
                let phase = if rating == ReviewRating::Again {
                    CardPhase::Relearning
                } else {
                    CardPhase::Review
                };
                (
                    MemoryState {
                        stability: s_short,
                        difficulty: d_next,
                    },
                    phase,
                    r,
                    rating == ReviewRating::Again && card.phase == CardPhase::Review,
                )
            }
            Some(prev) => {
                let r = self.retrievability(elapsed_days, prev.stability);
                let d_next = self.next_difficulty(prev.difficulty, rating);
                if rating == ReviewRating::Again {
                    let s_forget = self.next_forget_stability(d_next, prev.stability, r);
                    (
                        MemoryState {
                            stability: s_forget,
                            difficulty: d_next,
                        },
                        CardPhase::Relearning,
                        r,
                        true,
                    )
                } else {
                    let s_recall = self.next_recall_stability(d_next, prev.stability, r, rating);
                    (
                        MemoryState {
                            stability: s_recall,
                            difficulty: d_next,
                        },
                        CardPhase::Review,
                        r,
                        false,
                    )
                }
            }
        };

        let interval = match (card.phase, rating) {
            (CardPhase::New, ReviewRating::Again) => 0.01, // ~15 minutes intradaily step
            (CardPhase::New, ReviewRating::Hard) => 0.50,  // ~12 hours
            (_, ReviewRating::Again) => 1.0_f64.min(self.next_interval_days(new_mem.stability)),
            _ => self.next_interval_days(new_mem.stability),
        };

        let updated = FsrsCardState {
            card_id: card.card_id.clone(),
            phase: new_phase,
            memory: Some(new_mem),
            scheduled_interval_days: interval,
            due_epoch_days: now_epoch_days + interval,
            last_review_epoch_days: Some(now_epoch_days),
            reps: card.reps + 1,
            lapses: card.lapses + u32::from(add_lapse),
        };

        let log = ReviewLogEntry {
            card_id: card.card_id.clone(),
            review_epoch_days: now_epoch_days,
            rating,
            phase_before: card.phase,
            elapsed_days,
            predicted_retrievability: predicted_r,
            stability_after: new_mem.stability,
            difficulty_after: new_mem.difficulty,
            next_interval_days: interval,
        };

        (updated, log)
    }

    fn init_stability(&self, rating: ReviewRating) -> f64 {
        let idx = (rating as usize).saturating_sub(1).min(3);
        self.params.w[idx].max(0.1)
    }

    /// FSRS-5 initial difficulty: `D_0(G) = w_4 - exp(w_5 * (G - 1)) + 1`.
    fn init_difficulty(&self, rating: ReviewRating) -> f64 {
        let g = rating.as_f64();
        let d0 = self.params.w[4] - (self.params.w[5] * (g - 1.0)).exp() + 1.0;
        clamp_difficulty(d0)
    }

    /// FSRS-5 linear-damped difficulty update with mean reversion toward `D_0(Easy)`.
    fn next_difficulty(&self, d: f64, rating: ReviewRating) -> f64 {
        let g = rating.as_f64();
        let delta_d = -self.params.w[6] * (g - 3.0);
        let damped = d + delta_d * ((10.0 - d) / 9.0);
        let target_easy = self.init_difficulty(ReviewRating::Easy);
        let reverted = self.params.w[7] * target_easy + (1.0 - self.params.w[7]) * damped;
        clamp_difficulty(reverted)
    }

    /// FSRS-5 successful recall stability:
    /// `S'_r = S * (1 + exp(w_8) * (11 - D) * S^(-w_9) * (exp(w_10 * (1 - R)) - 1) * hard_penalty * easy_bonus)`
    fn next_recall_stability(&self, d: f64, s: f64, r: f64, rating: ReviewRating) -> f64 {
        let hard_penalty = if rating == ReviewRating::Hard {
            self.params.w[15]
        } else {
            1.0
        };
        let easy_bonus = if rating == ReviewRating::Easy {
            self.params.w[16]
        } else {
            1.0
        };
        let growth = self.params.w[8].exp()
            * (11.0 - d)
            * s.max(0.1).powf(-self.params.w[9])
            * ((self.params.w[10] * (1.0 - r)).exp() - 1.0)
            * hard_penalty
            * easy_bonus;
        (s * (1.0 + growth.max(0.0))).clamp(0.1, self.params.maximum_interval_days)
    }

    /// FSRS-5 post-lapse forget stability:
    /// `S'_f = min(S, w_11 * D^(-w_12) * ((S + 1)^w_13 - 1) * exp(w_14 * (1 - R)))`
    fn next_forget_stability(&self, d: f64, s: f64, r: f64) -> f64 {
        let raw = self.params.w[11]
            * d.powf(-self.params.w[12])
            * ((s + 1.0).powf(self.params.w[13]) - 1.0)
            * (self.params.w[14] * (1.0 - r)).exp();
        raw.min(s).clamp(0.1, self.params.maximum_interval_days)
    }

    /// FSRS-5 same-day short-term stability update:
    /// `S_short = S * exp(w_17 * (G - 3 + w_18))`
    fn short_term_stability(&self, s: f64, rating: ReviewRating) -> f64 {
        let g = rating.as_f64();
        let factor = (self.params.w[17] * (g - 3.0 + self.params.w[18])).exp();
        (s * factor).clamp(0.1, self.params.maximum_interval_days)
    }
}

fn clamp_difficulty(d: f64) -> f64 {
    d.clamp(1.0, 10.0)
}

/// Calibration diagnostics evaluating FSRS predictions against empirical recall outcomes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerCalibrationReport {
    pub evaluated_reviews: usize,
    pub empirical_retention_rate: f64,
    pub mean_predicted_retrievability: f64,
    pub log_loss: f64,
    pub brier_score: f64,
}

/// Evaluates binary log-loss and Brier score over non-New `ReviewLogEntry` histories.
pub fn evaluate_review_calibration(logs: &[ReviewLogEntry]) -> SchedulerCalibrationReport {
    let mature: Vec<&ReviewLogEntry> = logs
        .iter()
        .filter(|l| l.phase_before != CardPhase::New && l.elapsed_days >= 0.5)
        .collect();

    if mature.is_empty() {
        return SchedulerCalibrationReport {
            evaluated_reviews: 0,
            empirical_retention_rate: 1.0,
            mean_predicted_retrievability: 1.0,
            log_loss: 0.0,
            brier_score: 0.0,
        };
    }

    let n = mature.len() as f64;
    let mut recalled_sum = 0.0;
    let mut pred_sum = 0.0;
    let mut log_loss_sum = 0.0;
    let mut brier_sum = 0.0;

    for entry in mature {
        let y = if entry.rating.is_successful_recall() {
            1.0
        } else {
            0.0
        };
        let p = entry.predicted_retrievability.clamp(1e-6, 1.0 - 1e-6);
        recalled_sum += y;
        pred_sum += p;
        log_loss_sum += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln());
        brier_sum += (p - y).powi(2);
    }

    SchedulerCalibrationReport {
        evaluated_reviews: n as usize,
        empirical_retention_rate: recalled_sum / n,
        mean_predicted_retrievability: pred_sum / n,
        log_loss: log_loss_sum / n,
        brier_score: brier_sum / n,
    }
}

/// Classic SuperMemo-2 (SM-2) card state for legacy compatibility and deck migration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sm2CardState {
    pub card_id: String,
    pub easiness_factor: f64,
    pub repetitions: u32,
    pub interval_days: f64,
    pub due_epoch_days: f64,
    pub lapses: u32,
}

impl Sm2CardState {
    pub fn new(card_id: impl Into<String>, now_epoch_days: f64) -> Self {
        Self {
            card_id: card_id.into(),
            easiness_factor: 2.5,
            repetitions: 0,
            interval_days: 0.0,
            due_epoch_days: now_epoch_days,
            lapses: 0,
        }
    }

    /// Applies an SM-2 review mapping `ReviewRating` -> SM-2 quality `q` (`Again=1`, `Hard=3`, `Good=4`, `Easy=5`).
    pub fn apply_sm2_review(&self, rating: ReviewRating, now_epoch_days: f64) -> Self {
        let q: f64 = match rating {
            ReviewRating::Again => 1.0,
            ReviewRating::Hard => 3.0,
            ReviewRating::Good => 4.0,
            ReviewRating::Easy => 5.0,
        };

        let mut ef = self.easiness_factor + (0.1 - (5.0 - q) * (0.08 + (5.0 - q) * 0.02));
        ef = ef.max(1.3);

        let (reps, interval, lapses) = if q < 3.0 {
            (0, 1.0, self.lapses + 1)
        } else {
            let next_reps = self.repetitions + 1;
            let ivl = match next_reps {
                1 => 1.0,
                2 => 6.0,
                _ => (self.interval_days * ef).round().max(1.0),
            };
            (next_reps, ivl, self.lapses)
        };

        Self {
            card_id: self.card_id.clone(),
            easiness_factor: ef,
            repetitions: reps,
            interval_days: interval,
            due_epoch_days: now_epoch_days + interval,
            lapses,
        }
    }

    /// Migrates a legacy SM-2 card state into an equivalent FSRS-5 `FsrsCardState`.
    pub fn migrate_to_fsrs5(&self, now_epoch_days: f64) -> FsrsCardState {
        if self.repetitions == 0 && self.lapses == 0 {
            return FsrsCardState::new_unseen(&self.card_id, self.due_epoch_days);
        }
        // Map EF in [1.3, 3.0] inversely into FSRS difficulty in [1.0, 10.0]
        let ef_clamped = self.easiness_factor.clamp(1.3, 3.0);
        let difficulty = (10.0 - ((ef_clamped - 1.3) / 1.7) * 8.0).clamp(1.0, 10.0);
        let stability = self.interval_days.max(0.5);
        let last_review = (self.due_epoch_days - self.interval_days).min(now_epoch_days);

        FsrsCardState {
            card_id: self.card_id.clone(),
            phase: CardPhase::Review,
            memory: Some(MemoryState {
                stability,
                difficulty,
            }),
            scheduled_interval_days: self.interval_days,
            due_epoch_days: self.due_epoch_days,
            last_review_epoch_days: Some(last_review),
            reps: self.repetitions,
            lapses: self.lapses,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fsrs5_forgetting_curve_stability_growth_and_lapse_decay_behave_monotonically() {
        let sched = Fsrs5Scheduler::default();
        // At elapsed == stability, FSRS-5 retrievability must equal exactly 0.90!
        let r_at_s = sched.retrievability(10.0, 10.0);
        assert!((r_at_s - 0.90).abs() < 1e-6);

        let c0 = FsrsCardState::new_unseen("card-1", 100.0);
        let preview = sched.preview_next_states(&c0, 100.0);
        assert!(
            preview.easy.memory.unwrap().stability > preview.good.memory.unwrap().stability
        );
        assert!(
            preview.good.memory.unwrap().difficulty > preview.easy.memory.unwrap().difficulty
        );

        let (c1, log1) = sched.apply_review(&c0, ReviewRating::Good, 100.0);
        let s1 = c1.memory.unwrap().stability;
        let due1 = c1.due_epoch_days;

        // Recall on due date expands stability
        let (c2, log2) = sched.apply_review(&c1, ReviewRating::Good, due1);
        let s2 = c2.memory.unwrap().stability;
        assert!(s2 > s1 * 2.0);

        // Lapse shrinks stability below pre-lapse s2 and increments lapses
        let (c3, log3) = sched.apply_review(&c2, ReviewRating::Again, c2.due_epoch_days);
        assert!(c3.memory.unwrap().stability < s2);
        assert_eq!(c3.lapses, 1);

        let cal = evaluate_review_calibration(&[log1, log2, log3]);
        assert_eq!(cal.evaluated_reviews, 2);
        assert!(cal.brier_score >= 0.0 && cal.brier_score <= 1.0);
    }

    #[test]
    fn sm2_scheduler_and_migration_to_fsrs5_preserve_difficulty_ordering() {
        let easy_sm2 = Sm2CardState::new("c-easy", 0.0)
            .apply_sm2_review(ReviewRating::Easy, 0.0)
            .apply_sm2_review(ReviewRating::Easy, 1.0)
            .apply_sm2_review(ReviewRating::Easy, 7.0);
        let hard_sm2 = Sm2CardState::new("c-hard", 0.0)
            .apply_sm2_review(ReviewRating::Hard, 0.0)
            .apply_sm2_review(ReviewRating::Hard, 1.0)
            .apply_sm2_review(ReviewRating::Hard, 7.0);

        assert!(easy_sm2.interval_days > hard_sm2.interval_days);
        let fsrs_easy = easy_sm2.migrate_to_fsrs5(10.0);
        let fsrs_hard = hard_sm2.migrate_to_fsrs5(10.0);
        assert!(fsrs_easy.memory.unwrap().difficulty < fsrs_hard.memory.unwrap().difficulty);
    }
}
