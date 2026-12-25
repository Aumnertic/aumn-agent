//! Weekly & Monthly OKR Progress Scorer, Velocity Forecaster & Alignment Synthesizer.
//!
//! Tracks Objectives and Key Results (`BaselineToTarget`, `MilestoneRatio`,
//! `UpperBoundCeiling`), evaluates actual vs. expected linear pace across the
//! period, forecasts end-of-period landing scores via velocity projection,
//! audits calendar + commitment effort allocation against Objective strategic
//! weights to catch priority drift, and synthesizes executive weekly/monthly reviews.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsError, KnowledgeOpsResult,
    lifeos::{
        commitment_ledger::{CommitmentDirection, CommitmentLedger, CommitmentStatus},
        meeting_intelligence::CalendarMeetingEvent,
    },
};

pub type ObjectiveId = String;
pub type KeyResultId = String;

/// Measurementpolarity of a Key Result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KrMetricPolarity {
    /// Progress advances from `start_value` toward a higher `target_value` (e.g. ARR, test coverage).
    HigherIsBetter,
    /// Progress advances from `start_value` down toward a lower `target_value` (e.g. p99 latency, churn).
    LowerIsBetter,
    /// Threshold guardrail that must remain `<= target_value` throughout the cycle (e.g. SEV-1 count <= 1).
    GuardrailUpperCeiling,
}

/// Graded health status comparing actual KR progress against expected time-elapsed pace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum OkrHealthGrade {
    OnTrackGreen,
    NeedsAttentionAmber,
    OffTrackRed,
    StalledNoCheckIn,
}

/// Longitudinal check-in observation logged against a Key Result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KrCheckIn {
    pub timestamp_epoch_secs: i64,
    pub observed_value: f64,
    pub note: String,
    pub blocker: Option<String>,
}

/// Measurable Key Result belonging to an `Objective`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyResult {
    pub kr_id: KeyResultId,
    pub title: String,
    pub unit: String,
    pub polarity: KrMetricPolarity,
    pub start_value: f64,
    pub target_value: f64,
    pub current_value: f64,
    pub weight: f64,
    pub check_ins: Vec<KrCheckIn>,
}

impl KeyResult {
    /// Normalized completion score in `[0.0, 1.0]` following Google OKR scoring conventions.
    pub fn normalized_progress(&self) -> f64 {
        match self.polarity {
            KrMetricPolarity::HigherIsBetter => {
                let span = self.target_value - self.start_value;
                if span.abs() <= 1e-9 {
                    return if self.current_value >= self.target_value {
                        1.0
                    } else {
                        0.0
                    };
                }
                ((self.current_value - self.start_value) / span).clamp(0.0, 1.0)
            }
            KrMetricPolarity::LowerIsBetter => {
                let span = self.start_value - self.target_value;
                if span.abs() <= 1e-9 {
                    return if self.current_value <= self.target_value {
                        1.0
                    } else {
                        0.0
                    };
                }
                ((self.start_value - self.current_value) / span).clamp(0.0, 1.0)
            }
            KrMetricPolarity::GuardrailUpperCeiling => {
                if self.current_value <= self.target_value {
                    1.0
                } else {
                    let excess = self.current_value - self.target_value;
                    let denom = self.target_value.abs().max(1.0);
                    (1.0 - (excess / denom)).clamp(0.0, 1.0)
                }
            }
        }
    }
}

/// Strategic Objective grouping weighted Key Results over `[period_start_secs, period_end_secs]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Objective {
    pub objective_id: ObjectiveId,
    pub title: String,
    pub horizon_label: String,
    /// Relative strategic priority weight (e.g. `1.0`..`3.0`) used for effort-alignment auditing.
    pub strategic_weight: f64,
    pub period_start_epoch_secs: i64,
    pub period_end_epoch_secs: i64,
    pub key_results: Vec<KeyResult>,
}

/// Evaluated trajectory diagnostics for one Key Result at `now_epoch_secs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluatedKeyResult {
    pub kr_id: KeyResultId,
    pub title: String,
    pub current_progress: f64,
    pub expected_pace_progress: f64,
    pub projected_end_progress: f64,
    pub health: OkrHealthGrade,
    pub active_blocker: Option<String>,
}

/// Evaluated summary of an Objective including effort vs. strategic weight alignment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluatedObjective {
    pub objective_id: ObjectiveId,
    pub title: String,
    pub weighted_progress: f64,
    pub expected_pace_progress: f64,
    pub projected_end_progress: f64,
    pub overall_health: OkrHealthGrade,
    /// Share of strategic priority across all active objectives (`[0.0, 1.0]`).
    pub strategic_weight_share: f64,
    /// Share of actual executive time/commitments invested in this objective (`[0.0, 1.0]`).
    pub actual_effort_share: f64,
    /// `actual_effort_share - strategic_weight_share` (negative = starved high-priority objective!).
    pub alignment_drift: f64,
    pub evaluated_krs: Vec<EvaluatedKeyResult>,
}

/// Complete Weekly or Monthly Executive OKR Review artifact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutiveOkrReview {
    pub review_cadence: String,
    pub generated_at_epoch_secs: i64,
    pub portfolio_completion_score: f64,
    pub evaluated_objectives: Vec<EvaluatedObjective>,
    pub starved_priorities: Vec<String>,
    pub top_wins: Vec<String>,
    pub critical_blockers: Vec<String>,
    pub next_period_focus_priorities: Vec<String>,
    pub markdown: String,
}

/// OKR registry, velocity forecaster, and weekly/monthly executive review synthesizer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OkrReviewSynthesizer {
    objectives: BTreeMap<ObjectiveId, Objective>,
    /// Days without a check-in after which an incomplete KR is flagged `StalledNoCheckIn`.
    pub stale_checkin_threshold_days: f64,
}

impl OkrReviewSynthesizer {
    pub fn new() -> Self {
        Self {
            objectives: BTreeMap::new(),
            stale_checkin_threshold_days: 14.0,
        }
    }

    pub fn upsert_objective(&mut self, objective: Objective) {
        self.objectives
            .insert(objective.objective_id.clone(), objective);
    }

    pub fn objectives(&self) -> &BTreeMap<ObjectiveId, Objective> {
        &self.objectives
    }

    /// Logs a progress check-in against `(objective_id, kr_id)` and updates `current_value`.
    pub fn record_kr_checkin(
        &mut self,
        objective_id: &str,
        kr_id: &str,
        checkin: KrCheckIn,
    ) -> KnowledgeOpsResult<f64> {
        let obj = self
            .objectives
            .get_mut(objective_id)
            .ok_or_else(|| KnowledgeOpsError::NotFound {
                kind: "Objective",
                id: objective_id.to_string(),
            })?;
        let kr = obj
            .key_results
            .iter_mut()
            .find(|k| k.kr_id == kr_id)
            .ok_or_else(|| KnowledgeOpsError::NotFound {
                kind: "KeyResult",
                id: kr_id.to_string(),
            })?;

        kr.current_value = checkin.observed_value;
        kr.check_ins.push(checkin);
        kr.check_ins.sort_by_key(|c| c.timestamp_epoch_secs);
        Ok(kr.normalized_progress())
    }

    /// Synthesizes a Weekly or Monthly Executive Review comparing OKR pace against actual calendar & commitment effort.
    pub fn synthesize_review(
        &self,
        review_cadence: &str,
        meetings: &[CalendarMeetingEvent],
        ledger: &CommitmentLedger,
        now_epoch_secs: i64,
    ) -> ExecutiveOkrReview {
        let stale_days = if self.stale_checkin_threshold_days <= 0.0 {
            14.0
        } else {
            self.stale_checkin_threshold_days
        };

        let total_strategic_weight: f64 = self
            .objectives
            .values()
            .map(|o| o.strategic_weight.max(0.1))
            .sum::<f64>()
            .max(1e-9);

        let effort_by_obj = compute_effort_hours_by_objective(meetings, ledger);
        let total_effort_hrs: f64 = effort_by_obj.values().sum::<f64>();

        let mut evaluated_objectives = Vec::new();
        let mut top_wins = Vec::new();
        let mut critical_blockers = Vec::new();
        let mut starved_priorities = Vec::new();

        for obj in self.objectives.values() {
            let period_span = (obj.period_end_epoch_secs - obj.period_start_epoch_secs).max(86_400) as f64;
            let elapsed_ratio = ((now_epoch_secs - obj.period_start_epoch_secs) as f64 / period_span)
                .clamp(0.01, 1.0);

            let mut kr_evals = Vec::new();
            let mut w_prog_sum = 0.0;
            let mut w_proj_sum = 0.0;
            let mut kr_weight_total = 0.0;
            let mut worst_grade = OkrHealthGrade::OnTrackGreen;

            for kr in &obj.key_results {
                let w = kr.weight.max(0.1);
                let prog = kr.normalized_progress();
                let expected = if kr.polarity == KrMetricPolarity::GuardrailUpperCeiling {
                    1.0
                } else {
                    elapsed_ratio
                };

                let projected = if kr.polarity == KrMetricPolarity::GuardrailUpperCeiling {
                    prog
                } else {
                    (prog / elapsed_ratio).clamp(0.0, 1.0)
                };

                let is_stale = prog < 0.99
                    && kr.check_ins.last().is_none_or(|last| {
                        ((now_epoch_secs - last.timestamp_epoch_secs).max(0) as f64 / 86_400.0)
                            > stale_days
                    });

                let lag = expected - prog;
                let health = if is_stale && elapsed_ratio >= 0.20 {
                    OkrHealthGrade::StalledNoCheckIn
                } else if lag <= 0.08 {
                    OkrHealthGrade::OnTrackGreen
                } else if lag <= 0.22 {
                    OkrHealthGrade::NeedsAttentionAmber
                } else {
                    OkrHealthGrade::OffTrackRed
                };

                if health > worst_grade {
                    worst_grade = health;
                }

                if prog >= 0.80 || (prog >= expected + 0.12 && prog >= 0.40) {
                    top_wins.push(format!(
                        "[{}] `{}` reached {:.0}% completion ({:.1} / {:.1} {})",
                        obj.title,
                        kr.title,
                        prog * 100.0,
                        kr.current_value,
                        kr.target_value,
                        kr.unit
                    ));
                }

                let active_blocker = kr.check_ins.last().and_then(|c| c.blocker.clone());
                if let Some(ref blk) = active_blocker {
                    critical_blockers.push(format!("[{} -> {}] {}", obj.title, kr.title, blk));
                } else if matches!(health, OkrHealthGrade::OffTrackRed | OkrHealthGrade::StalledNoCheckIn) {
                    critical_blockers.push(format!(
                        "[{} -> {}] {:?} ({:.0}% actual vs {:.0}% expected pace)",
                        obj.title,
                        kr.title,
                        health,
                        prog * 100.0,
                        expected * 100.0
                    ));
                }

                w_prog_sum += prog * w;
                w_proj_sum += projected * w;
                kr_weight_total += w;

                kr_evals.push(EvaluatedKeyResult {
                    kr_id: kr.kr_id.clone(),
                    title: kr.title.clone(),
                    current_progress: prog,
                    expected_pace_progress: expected,
                    projected_end_progress: projected,
                    health,
                    active_blocker,
                });
            }

            let obj_prog = if kr_weight_total > 0.0 {
                w_prog_sum / kr_weight_total
            } else {
                0.0
            };
            let obj_proj = if kr_weight_total > 0.0 {
                w_proj_sum / kr_weight_total
            } else {
                0.0
            };

            let weight_share = obj.strategic_weight.max(0.1) / total_strategic_weight;
            let actual_share = if total_effort_hrs > 0.0 {
                effort_by_obj.get(&obj.objective_id).copied().unwrap_or(0.0) / total_effort_hrs
            } else {
                weight_share
            };
            let drift = actual_share - weight_share;

            if drift <= -0.15 && obj_prog < elapsed_ratio {
                starved_priorities.push(format!(
                    "`{}` holds {:.0}% strategic weight but received only {:.0}% of calendar/commitment bandwidth (progress {:.0}%).",
                    obj.title,
                    weight_share * 100.0,
                    actual_share * 100.0,
                    obj_prog * 100.0
                ));
            }

            evaluated_objectives.push(EvaluatedObjective {
                objective_id: obj.objective_id.clone(),
                title: obj.title.clone(),
                weighted_progress: obj_prog,
                expected_pace_progress: elapsed_ratio,
                projected_end_progress: obj_proj,
                overall_health: worst_grade,
                strategic_weight_share: weight_share,
                actual_effort_share: actual_share,
                alignment_drift: drift,
                evaluated_krs: kr_evals,
            });
        }

        let portfolio_score = if evaluated_objectives.is_empty() {
            0.0
        } else {
            evaluated_objectives
                .iter()
                .map(|o| o.weighted_progress * o.strategic_weight_share)
                .sum()
        };

        let next_focus = prioritize_next_period_actions(&evaluated_objectives, &starved_priorities, ledger);
        let markdown = render_okr_review_markdown(
            review_cadence,
            portfolio_score,
            &evaluated_objectives,
            &top_wins,
            &critical_blockers,
            &starved_priorities,
            &next_focus,
        );

        ExecutiveOkrReview {
            review_cadence: review_cadence.to_string(),
            generated_at_epoch_secs: now_epoch_secs,
            portfolio_completion_score: portfolio_score,
            evaluated_objectives,
            starved_priorities,
            top_wins,
            critical_blockers,
            next_period_focus_priorities: next_focus,
            markdown,
        }
    }
}

fn compute_effort_hours_by_objective(
    meetings: &[CalendarMeetingEvent],
    ledger: &CommitmentLedger,
) -> BTreeMap<ObjectiveId, f64> {
    let mut hours: BTreeMap<ObjectiveId, f64> = BTreeMap::new();
    for m in meetings {
        if let Some(ref oid) = m.linked_objective_id {
            *hours.entry(oid.clone()).or_insert(0.0) += (m.duration_minutes() as f64) / 60.0;
        }
    }
    for rec in ledger.all_records() {
        if rec.direction == CommitmentDirection::OwedByMe
            && rec.status != CommitmentStatus::Cancelled
            && let Some(ref oid) = rec.linked_objective_id
        {
            // Weight each active/completed deliverable at ~1.5 executive deep-work hours
            *hours.entry(oid.clone()).or_insert(0.0) += 1.5 * rec.priority_weight;
        }
    }
    hours
}

fn prioritize_next_period_actions(
    objectives: &[EvaluatedObjective],
    starved: &[String],
    ledger: &CommitmentLedger,
) -> Vec<String> {
    let mut focus = Vec::new();

    for s in starved.iter().take(2) {
        focus.push(format!("Rebalance calendar bandwidth: {s}"));
    }

    let mut lagging_krs: Vec<(&str, &EvaluatedKeyResult, f64)> = Vec::new();
    for obj in objectives {
        for kr in &obj.evaluated_krs {
            if matches!(
                kr.health,
                OkrHealthGrade::OffTrackRed
                    | OkrHealthGrade::NeedsAttentionAmber
                    | OkrHealthGrade::StalledNoCheckIn
            ) {
                let gap = (kr.expected_pace_progress - kr.current_progress).max(0.05)
                    * obj.strategic_weight_share;
                lagging_krs.push((&obj.title, kr, gap));
            }
        }
    }
    lagging_krs.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));

    for (obj_title, kr, _) in lagging_krs.into_iter().take(3) {
        focus.push(format!(
            "Unblock `{}` ({}) — raise from {:.0}% toward {:.0}% pace target.",
            kr.title,
            obj_title,
            kr.current_progress * 100.0,
            kr.expected_pace_progress * 100.0
        ));
    }

    let overdue_owed = ledger
        .active_by_direction(CommitmentDirection::OwedByMe, None)
        .into_iter()
        .filter(|r| r.status == CommitmentStatus::Overdue)
        .count();
    if overdue_owed > 0 {
        focus.push(format!(
            "Clear {overdue_owed} overdue personal commitment(s) to restore stakeholder trust."
        ));
    }

    focus.truncate(5);
    focus
}

fn render_okr_review_markdown(
    cadence: &str,
    portfolio_score: f64,
    objectives: &[EvaluatedObjective],
    wins: &[String],
    blockers: &[String],
    starved: &[String],
    next_focus: &[String],
) -> String {
    let mut md = String::with_capacity(2560);
    let _ = writeln!(
        md,
        "# {cadence} Executive OKR & Strategic Alignment Review"
    );
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "**Portfolio Weighted Completion:** {:.1}%",
        portfolio_score * 100.0
    );
    let _ = writeln!(md);

    let _ = writeln!(md, "## Objective Scorecard & Effort Alignment");
    let _ = writeln!(
        md,
        "| Objective | Progress | Expected Pace | Projected Landing | Health | Priority Share | Effort Share |"
    );
    let _ = writeln!(
        md,
        "| :--- | :--- | :--- | :--- | :--- | :--- | :--- |"
    );
    for o in objectives {
        let _ = writeln!(
            md,
            "| {} | {:.0}% | {:.0}% | {:.0}% | {:?} | {:.0}% | {:.0}% |",
            o.title,
            o.weighted_progress * 100.0,
            o.expected_pace_progress * 100.0,
            o.projected_end_progress * 100.0,
            o.overall_health,
            o.strategic_weight_share * 100.0,
            o.actual_effort_share * 100.0,
        );
    }
    let _ = writeln!(md);

    if !wins.is_empty() {
        let _ = writeln!(md, "## Key Wins & Momentum");
        for w in wins {
            let _ = writeln!(md, "- {w}");
        }
        let _ = writeln!(md);
    }

    if !blockers.is_empty() {
        let _ = writeln!(md, "## Off-Track Key Results & Blockers");
        for b in blockers {
            let _ = writeln!(md, "- {b}");
        }
        let _ = writeln!(md);
    }

    if !starved.is_empty() {
        let _ = writeln!(md, "## Strategic Priority vs. Time Allocation Drift");
        for s in starved {
            let _ = writeln!(md, "- {s}");
        }
        let _ = writeln!(md);
    }

    let _ = writeln!(md, "## Recommended Focus Priorities for Next Period");
    for (idx, item) in next_focus.iter().enumerate() {
        let _ = writeln!(md, "{}. {}", idx + 1, item);
    }

    md
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_okr_polarities_detects_starved_high_priority_objective_and_synthesizes_review() {
        let mut synth = OkrReviewSynthesizer::new();
        let start = 1_760_000_000;
        let end = start + 90 * 86_400; // 90-day quarter
        let mid = start + 45 * 86_400; // 50% elapsed

        // High-priority Objective 1 (weight 3.0) lagging at 20% with zero calendar time!
        synth.upsert_objective(Objective {
            objective_id: "obj-reliability".into(),
            title: "Harden Multi-Region Reliability".into(),
            horizon_label: "Q4".into(),
            strategic_weight: 3.0,
            period_start_epoch_secs: start,
            period_end_epoch_secs: end,
            key_results: vec![KeyResult {
                kr_id: "kr-lat".into(),
                title: "Cut WAN p99 latency from 200ms to 100ms".into(),
                unit: "ms".into(),
                polarity: KrMetricPolarity::LowerIsBetter,
                start_value: 200.0,
                target_value: 100.0,
                current_value: 180.0, // only 20% progress at 50% quarter elapsed
                weight: 1.0,
                check_ins: vec![KrCheckIn {
                    timestamp_epoch_secs: mid - 2 * 86_400,
                    observed_value: 180.0,
                    note: "Initial index tuning".into(),
                    blocker: Some("Awaiting regional read-replica provisioning".into()),
                }],
            }],
        });

        // Lower-priority Objective 2 (weight 1.0) ahead of schedule at 85% and absorbing 100% of meetings!
        synth.upsert_objective(Objective {
            objective_id: "obj-internal".into(),
            title: "Refresh Internal Admin Portal".into(),
            horizon_label: "Q4".into(),
            strategic_weight: 1.0,
            period_start_epoch_secs: start,
            period_end_epoch_secs: end,
            key_results: vec![KeyResult {
                kr_id: "kr-migrated".into(),
                title: "Migrate 20 legacy admin views".into(),
                unit: "views".into(),
                polarity: KrMetricPolarity::HigherIsBetter,
                start_value: 0.0,
                target_value: 20.0,
                current_value: 17.0, // 85% progress
                weight: 1.0,
                check_ins: vec![KrCheckIn {
                    timestamp_epoch_secs: mid - 86_400,
                    observed_value: 17.0,
                    note: "17 views live".into(),
                    blocker: None,
                }],
            }],
        });

        let meetings = vec![CalendarMeetingEvent {
            meeting_id: "m-admin".into(),
            title: "Admin Portal Sprint Sync".into(),
            start_epoch_secs: mid - 7_200,
            end_epoch_secs: mid,
            attendee_ids: vec!["me".into()],
            explicit_agenda: Vec::new(),
            linked_objective_id: Some("obj-internal".into()),
            is_optional: false,
        }];

        let review = synth.synthesize_review("Weekly", &meetings, &CommitmentLedger::default(), mid);
        assert_eq!(review.starved_priorities.len(), 1);
        assert!(review.starved_priorities[0].contains("Harden Multi-Region Reliability"));
        assert!(!review.top_wins.is_empty());
        assert!(!review.critical_blockers.is_empty());
        assert!(review.markdown.contains("## Strategic Priority vs. Time Allocation Drift"));
    }
}
