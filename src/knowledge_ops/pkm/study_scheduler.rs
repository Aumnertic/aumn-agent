//! Daily Study Queue Planner, Sibling Burying, Leech Detector & 30-Day Workload Forecaster.
//!
//! Builds daily FSRS-5 review sessions respecting daily new/review caps, tag/deck
//! filters, overdue retrievability urgency ordering, and automatic sibling burying
//! (preventing two clozes or forward+reverse siblings from appearing on the same day).
//! Detects high-lapse leeches for Zettelkasten note refactoring and projects future
//! daily review load via deterministic retention simulation.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::pkm::{
    flashcard_extractor::{CardId, ExtractedFlashcard},
    fsrs::{CardPhase, Fsrs5Scheduler, FsrsCardState, ReviewRating},
};

/// Policy limits for constructing a daily spaced-repetition study queue.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudySessionPolicy {
    pub max_reviews_per_day: usize,
    pub max_new_cards_per_day: usize,
    pub bury_siblings_same_day: bool,
    pub required_tag_prefix: Option<String>,
    pub leech_lapse_threshold: u32,
    pub leech_difficulty_threshold: f64,
}

impl Default for StudySessionPolicy {
    fn default() -> Self {
        Self {
            max_reviews_per_day: 120,
            max_new_cards_per_day: 20,
            bury_siblings_same_day: true,
            required_tag_prefix: None,
            leech_lapse_threshold: 4,
            leech_difficulty_threshold: 8.6,
        }
    }
}

/// Actionable item placed into today's scheduled review queue.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedStudyCard {
    pub card_id: CardId,
    pub sibling_group_id: String,
    pub phase: CardPhase,
    pub current_retrievability: f64,
    pub overdue_days: f64,
    pub priority_score: f64,
}

/// Assembled daily study plan including buried sibling diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyStudyQueue {
    pub session_epoch_days: f64,
    pub due_reviews_selected: usize,
    pub new_cards_selected: usize,
    pub buried_sibling_card_ids: Vec<CardId>,
    pub backlog_overflow_count: usize,
    pub ordered_queue: Vec<QueuedStudyCard>,
}

/// Diagnostic remediation alert for a chronically forgotten ("leech") flashcard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeechRemediationAlert {
    pub card_id: CardId,
    pub source_note_id: String,
    pub lapses: u32,
    pub difficulty: f64,
    pub front_prompt: String,
    pub recommended_action: String,
}

/// Projected daily workload point in a multi-day horizon forecast.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkloadForecastDay {
    pub day_offset: usize,
    pub epoch_day: f64,
    pub projected_due_reviews: usize,
    pub projected_new_introduced: usize,
    pub mean_vault_retrievability: f64,
}

/// Daily queue builder, leech auditor, and workload simulator.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StudyQueuePlanner {
    pub policy: StudySessionPolicy,
}

impl StudyQueuePlanner {
    pub fn new(policy: StudySessionPolicy) -> Self {
        Self { policy }
    }

    /// Builds a prioritized daily review & new-card queue at `now_epoch_days`.
    pub fn build_daily_queue(
        &self,
        scheduler: &Fsrs5Scheduler,
        cards_meta: &BTreeMap<CardId, ExtractedFlashcard>,
        states: &BTreeMap<CardId, FsrsCardState>,
        already_reviewed_sibling_groups_today: &BTreeSet<String>,
        now_epoch_days: f64,
    ) -> DailyStudyQueue {
        let mut active_sibling_groups = already_reviewed_sibling_groups_today.clone();
        let mut buried_siblings = Vec::new();

        let mut due_candidates: Vec<(QueuedStudyCard, bool)> = Vec::new();
        let mut new_candidates: Vec<QueuedStudyCard> = Vec::new();

        for (cid, meta) in cards_meta {
            if !self.matches_tag_filter(meta) {
                continue;
            }
            let state = states
                .get(cid)
                .cloned()
                .unwrap_or_else(|| FsrsCardState::new_unseen(cid, now_epoch_days));

            if state.phase == CardPhase::New {
                new_candidates.push(QueuedStudyCard {
                    card_id: cid.clone(),
                    sibling_group_id: meta.sibling_group_id.clone(),
                    phase: CardPhase::New,
                    current_retrievability: 0.0,
                    overdue_days: 0.0,
                    priority_score: 0.5,
                });
                continue;
            }

            if state.due_epoch_days <= now_epoch_days + 1e-6 {
                let r = scheduler.current_card_retrievability(&state, now_epoch_days);
                let overdue = (now_epoch_days - state.due_epoch_days).max(0.0);
                let is_intraday = matches!(state.phase, CardPhase::Learning | CardPhase::Relearning);
                // Urgency combines forgetting risk (1 - R) with intraday relearning priority
                let priority = (1.0 - r)
                    + (overdue / (state.scheduled_interval_days.max(1.0))) * 0.25
                    + if is_intraday { 1.50 } else { 0.0 };

                due_candidates.push((
                    QueuedStudyCard {
                        card_id: cid.clone(),
                        sibling_group_id: meta.sibling_group_id.clone(),
                        phase: state.phase,
                        current_retrievability: r,
                        overdue_days: overdue,
                        priority_score: priority,
                    },
                    is_intraday,
                ));
            }
        }

        // Highest priority / lowest retrievability due reviews first
        due_candidates.sort_by(|a, b| {
            b.0.priority_score
                .partial_cmp(&a.0.priority_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.card_id.cmp(&b.0.card_id))
        });

        // Deterministic ordering for unseen cards by source note and line number
        new_candidates.sort_by(|a, b| {
            let ma = &cards_meta[&a.card_id];
            let mb = &cards_meta[&b.card_id];
            ma.source_note_id
                .cmp(&mb.source_note_id)
                .then_with(|| ma.source_line.cmp(&mb.source_line))
                .then_with(|| a.card_id.cmp(&b.card_id))
        });

        let mut ordered_queue = Vec::new();
        let mut due_selected = 0usize;
        let mut overflow = 0usize;

        for (item, _) in due_candidates {
            if self.policy.bury_siblings_same_day
                && active_sibling_groups.contains(&item.sibling_group_id)
            {
                buried_siblings.push(item.card_id);
                continue;
            }
            if due_selected >= self.policy.max_reviews_per_day {
                overflow += 1;
                continue;
            }
            active_sibling_groups.insert(item.sibling_group_id.clone());
            ordered_queue.push(item);
            due_selected += 1;
        }

        // Scale back new cards automatically when due backlog saturates the daily review budget
        let remaining_review_headroom = self.policy.max_reviews_per_day.saturating_sub(due_selected);
        let effective_new_cap = self
            .policy
            .max_new_cards_per_day
            .min(remaining_review_headroom);

        let mut new_selected = 0usize;
        for item in new_candidates {
            if new_selected >= effective_new_cap {
                break;
            }
            if self.policy.bury_siblings_same_day
                && active_sibling_groups.contains(&item.sibling_group_id)
            {
                buried_siblings.push(item.card_id);
                continue;
            }
            active_sibling_groups.insert(item.sibling_group_id.clone());
            ordered_queue.push(item);
            new_selected += 1;
        }

        DailyStudyQueue {
            session_epoch_days: now_epoch_days,
            due_reviews_selected: due_selected,
            new_cards_selected: new_selected,
            buried_sibling_card_ids: buried_siblings,
            backlog_overflow_count: overflow,
            ordered_queue,
        }
    }

    /// Identifies chronically failing "leech" flashcards and prescribes concrete remediation.
    pub fn detect_leeches(
        &self,
        cards_meta: &BTreeMap<CardId, ExtractedFlashcard>,
        states: &BTreeMap<CardId, FsrsCardState>,
    ) -> Vec<LeechRemediationAlert> {
        let mut alerts = Vec::new();
        for (cid, state) in states {
            let diff = state.memory.map(|m| m.difficulty).unwrap_or(0.0);
            let is_leech = state.lapses >= self.policy.leech_lapse_threshold
                || (state.lapses >= 2 && diff >= self.policy.leech_difficulty_threshold);
            if !is_leech {
                continue;
            }
            let Some(meta) = cards_meta.get(cid) else {
                continue;
            };
            let answer_words = meta.back_answer.split_whitespace().count();
            let recommendation = if answer_words > 22 {
                "Answer exceeds 22 words: split into multiple atomic clozes or Zettelkasten sub-cards.".to_string()
            } else if meta.heading_breadcrumb.is_empty() {
                "Ambiguous context-free prompt: anchor card under a specific note heading or add cue disambiguation.".to_string()
            } else {
                "High interference leech: add concrete mnemonic example or prerequisite link in source note.".to_string()
            };

            alerts.push(LeechRemediationAlert {
                card_id: cid.clone(),
                source_note_id: meta.source_note_id.clone(),
                lapses: state.lapses,
                difficulty: diff,
                front_prompt: meta.front_prompt.clone(),
                recommended_action: recommendation,
            });
        }

        alerts.sort_by(|a, b| {
            b.lapses
                .cmp(&a.lapses)
                .then_with(|| {
                    b.difficulty
                        .partial_cmp(&a.difficulty)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        alerts
    }

    /// Simulates `horizon_days` of daily FSRS-5 reviews deterministically to forecast future review load.
    pub fn forecast_workload(
        &self,
        scheduler: &Fsrs5Scheduler,
        cards_meta: &BTreeMap<CardId, ExtractedFlashcard>,
        initial_states: &BTreeMap<CardId, FsrsCardState>,
        start_epoch_days: f64,
        horizon_days: usize,
    ) -> Vec<WorkloadForecastDay> {
        let mut sim_states = initial_states.clone();
        let mut forecast = Vec::with_capacity(horizon_days);

        for day_idx in 0..horizon_days {
            let day_epoch = start_epoch_days + (day_idx as f64);
            let queue = self.build_daily_queue(
                scheduler,
                cards_meta,
                &sim_states,
                &BTreeSet::new(),
                day_epoch,
            );

            for item in &queue.ordered_queue {
                let prev = sim_states
                    .get(&item.card_id)
                    .cloned()
                    .unwrap_or_else(|| FsrsCardState::new_unseen(&item.card_id, day_epoch));

                // Deterministic outcome expectation: if retrievability < 0.72 on mature review, model occasional lapse
                let simulated_grade = if prev.phase != CardPhase::New && item.current_retrievability < 0.70 {
                    ReviewRating::Again
                } else {
                    ReviewRating::Good
                };
                let (next_state, _) = scheduler.apply_review(&prev, simulated_grade, day_epoch);
                sim_states.insert(item.card_id.clone(), next_state);
            }

            let active_states: Vec<&FsrsCardState> = sim_states
                .values()
                .filter(|s| s.phase != CardPhase::New)
                .collect();
            let mean_r = if active_states.is_empty() {
                1.0
            } else {
                let sum_r: f64 = active_states
                    .iter()
                    .map(|s| scheduler.current_card_retrievability(s, day_epoch))
                    .sum();
                sum_r / (active_states.len() as f64)
            };

            forecast.push(WorkloadForecastDay {
                day_offset: day_idx,
                epoch_day: day_epoch,
                projected_due_reviews: queue.due_reviews_selected,
                projected_new_introduced: queue.new_cards_selected,
                mean_vault_retrievability: mean_r,
            });
        }

        forecast
    }

    fn matches_tag_filter(&self, meta: &ExtractedFlashcard) -> bool {
        let Some(ref prefix) = self.policy.required_tag_prefix else {
            return true;
        };
        let norm = prefix.trim().trim_start_matches('#').to_lowercase();
        meta.tags
            .iter()
            .any(|t| t == &norm || t.starts_with(&format!("{norm}/")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::pkm::{
        flashcard_extractor::FlashcardExtractor,
        markdown_parser::parse_markdown_note,
    };

    #[test]
    fn buries_siblings_on_same_day_detects_leeches_and_forecasts_horizon() {
        let md = r#"---
title: Memory Systems
tags: [cs/arch]
---
- TLB ::: Translation Lookaside Buffer
- Page Walk :: Hardware page table traversal on TLB miss
"#;
        let note = parse_markdown_note("cs/vm.md", md).unwrap();
        let extracted = FlashcardExtractor::default().extract_from_note("cs/vm", &note);
        assert_eq!(extracted.len(), 3); // 2 siblings + 1 standalone

        let cards_meta: BTreeMap<CardId, ExtractedFlashcard> = extracted
            .into_iter()
            .map(|c| (c.card_id.clone(), c))
            .collect();

        let sched = Fsrs5Scheduler::default();
        let planner = StudyQueuePlanner::default();
        let states = BTreeMap::new();

        // Day 1: Only 2 cards should be scheduled because the 2nd TLB direction is buried as a sibling!
        let q1 = planner.build_daily_queue(&sched, &cards_meta, &states, &BTreeSet::new(), 1000.0);
        assert_eq!(q1.new_cards_selected, 2);
        assert_eq!(q1.buried_sibling_card_ids.len(), 1);

        // Forecast 14 days
        let forecast = planner.forecast_workload(&sched, &cards_meta, &states, 1000.0, 14);
        assert_eq!(forecast.len(), 14);
        assert!(forecast[13].mean_vault_retrievability > 0.85);
    }
}
