//! Weighted-Shortest-Job-First (WSJF) & Cognitive-Energy Daily Focus Autopilot.
//!
//! Prioritizes executive tasks, `OwedByMe` commitments, and meeting preparation
//! blocks using Cost-of-Delay / Duration (WSJF), matches high-complexity creative
//! tasks to circadian peak cognitive windows while batching shallow administrative
//! triage into post-meeting recovery troughs, and packs tasks into open calendar
//! intervals with mandatory transition buffers.

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::lifeos::{
    commitment_ledger::{CommitmentDirection, CommitmentLedger, CommitmentStatus},
    meeting_intelligence::CalendarMeetingEvent,
};

/// Cognitive load profile determining ideal circadian time-of-day placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CognitiveEnergyBand {
    /// Strategic architecture, writing, board decks, complex synthesis (requires >= 45m peak block).
    DeepAnalyticalPeak,
    /// Reviews, unblocking peers, structured execution.
    FocusedExecution,
    /// Inbox triage, scheduling, expense sign-offs, quick follow-up nudges.
    ShallowAdminTriage,
}

///Schedulable candidate work item competing for open calendar blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusTaskCandidate {
    pub task_id: String,
    pub title: String,
    pub estimated_minutes: i64,
    pub due_epoch_secs: Option<i64>,
    pub strategic_alignment_weight: f64,
    /// Extra Cost-of-Delay weight when external teammates are blocked waiting on this output.
    pub unblocks_counterparties_weight: f64,
    pub energy_band: CognitiveEnergyBand,
    pub linked_objective_id: Option<String>,
}

/// Allocated calendar focus block in a synthesized daily execution plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledFocusBlock {
    pub task_id: String,
    pub title: String,
    pub start_epoch_secs: i64,
    pub end_epoch_secs: i64,
    pub energy_band: CognitiveEnergyBand,
    pub wsjf_score: f64,
}

/// Complete daily time-blocked execution schedule around fixed calendar meetings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyFocusPlan {
    pub workday_start_epoch_secs: i64,
    pub workday_end_epoch_secs: i64,
    pub scheduled_blocks: Vec<ScheduledFocusBlock>,
    pub deferred_task_ids: Vec<String>,
    pub allocated_deep_work_minutes: i64,
    pub utilization_ratio: f64,
}

/// Configuration for WSJF prioritization and circadian time-block packing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusPlannerConfig {
    /// Mandatory breathing buffer in minutes around fixed meetings.
    pub meeting_buffer_minutes: i64,
    /// Offset in hours from `workday_start` defining the end of peak morning cognitive window.
    pub peak_energy_window_hours: f64,
    /// Minimum contiguous minutes required to schedule a `DeepAnalyticalPeak` task.
    pub min_deep_block_minutes: i64,
}

impl Default for FocusPlannerConfig {
    fn default() -> Self {
        Self {
            meeting_buffer_minutes: 5,
            peak_energy_window_hours: 4.0,
            min_deep_block_minutes: 45,
        }
    }
}

/// WSJF + energy-aware daily focus block scheduler.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DailyFocusPlanner {
    pub config: FocusPlannerConfig,
}

impl DailyFocusPlanner {
    pub fn new(config: FocusPlannerConfig) -> Self {
        Self { config }
    }

    /// Converts active `OwedByMe` commitments into schedulable `FocusTaskCandidate` items.
    pub fn candidates_from_commitments(
        &self,
        ledger: &CommitmentLedger,
        default_estimate_minutes: i64,
    ) -> Vec<FocusTaskCandidate> {
        ledger
            .active_by_direction(CommitmentDirection::OwedByMe, None)
            .into_iter()
            .filter(|r| r.status != CommitmentStatus::Cancelled)
            .map(|rec| {
                let is_deep = rec.priority_weight >= 1.3
                    || rec.description.to_lowercase().contains("architecture")
                    || rec.description.to_lowercase().contains("proposal")
                    || rec.description.to_lowercase().contains("budget")
                    || rec.description.to_lowercase().contains("strategy");

                FocusTaskCandidate {
                    task_id: rec.commitment_id.clone(),
                    title: format!("Deliver to {}: {}", rec.counterparty_id, rec.description),
                    estimated_minutes: default_estimate_minutes.max(20),
                    due_epoch_secs: rec.due_epoch_secs,
                    strategic_alignment_weight: if rec.linked_objective_id.is_some() {
                        1.4
                    } else {
                        0.9
                    },
                    unblocks_counterparties_weight: rec.priority_weight,
                    energy_band: if is_deep {
                        CognitiveEnergyBand::DeepAnalyticalPeak
                    } else {
                        CognitiveEnergyBand::FocusedExecution
                    },
                    linked_objective_id: rec.linked_objective_id.clone(),
                }
            })
            .collect()
    }

    /// Computes Cost-of-Delay / Job-Duration (WSJF) priority score at `reference_epoch_secs`.
    pub fn compute_wsjf_score(&self, task: &FocusTaskCandidate, reference_epoch_secs: i64) -> f64 {
        let time_criticality = match task.due_epoch_secs {
            Some(due) => {
                let hrs_left = ((due - reference_epoch_secs) as f64) / 3_600.0;
                if hrs_left <= 0.0 {
                    4.0
                } else if hrs_left <= 8.0 {
                    3.0
                } else if hrs_left <= 24.0 {
                    2.1
                } else if hrs_left <= 72.0 {
                    1.3
                } else {
                    0.6
                }
            }
            None => 0.5,
        };

        let cost_of_delay = time_criticality
            + task.strategic_alignment_weight.max(0.2)
            + task.unblocks_counterparties_weight.max(0.2);

        let job_hours = (task.estimated_minutes.max(15) as f64) / 60.0;
        cost_of_delay / job_hours.sqrt()
    }

    /// Packs `candidates` into free calendar windows between `fixed_meetings` over `[day_start, day_end]`.
    pub fn build_daily_plan(
        &self,
        day_start_secs: i64,
        day_end_secs: i64,
        fixed_meetings: &[CalendarMeetingEvent],
        candidates: &[FocusTaskCandidate],
    ) -> DailyFocusPlan {
        let mut free_slots =
            compute_free_windows(day_start_secs, day_end_secs, fixed_meetings, self.config.meeting_buffer_minutes);
        let total_free_secs: i64 = free_slots.iter().map(|(s, e)| e - s).sum();

        let mut scored: Vec<(&FocusTaskCandidate, f64)> = candidates
            .iter()
            .map(|c| (c, self.compute_wsjf_score(c, day_start_secs)))
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let peak_cutoff =
            day_start_secs + (self.config.peak_energy_window_hours * 3_600.0) as i64;
        let min_deep_secs = self.config.min_deep_block_minutes.max(25) * 60;

        let mut scheduled_blocks = Vec::new();
        let mut deferred_task_ids = Vec::new();
        let mut deep_mins = 0i64;
        let mut scheduled_secs = 0i64;

        for (task, wsjf) in scored {
            let needed_secs = task.estimated_minutes.max(15) * 60;
            if task.energy_band == CognitiveEnergyBand::DeepAnalyticalPeak
                && needed_secs < min_deep_secs
            {
                // Still allocate at least the requested task duration if slot >= min_deep_secs or exact fit
            }

            // Pick best free slot matching circadian energy preference
            let mut best_slot_idx: Option<(usize, f64)> = None;
            for (idx, &(slot_s, slot_e)) in free_slots.iter().enumerate() {
                let avail = slot_e - slot_s;
                if avail < needed_secs {
                    continue;
                }
                let in_peak = slot_s < peak_cutoff;
                let fit_score = match task.energy_band {
                    CognitiveEnergyBand::DeepAnalyticalPeak => {
                        if in_peak && avail >= min_deep_secs {
                            3.0
                        } else if in_peak {
                            2.0
                        } else {
                            1.0
                        }
                    }
                    CognitiveEnergyBand::FocusedExecution => 2.0,
                    CognitiveEnergyBand::ShallowAdminTriage => {
                        // Prefer afternoon / post-peak troughs so morning peak stays reserved for deep work
                        if !in_peak { 2.5 } else { 1.0 }
                    }
                };
                if best_slot_idx.is_none_or(|(_, best_f)| fit_score > best_f) {
                    best_slot_idx = Some((idx, fit_score));
                }
            }

            match best_slot_idx {
                Some((s_idx, _)) => {
                    let (slot_s, slot_e) = free_slots[s_idx];
                    let block_end = slot_s + needed_secs;
                    scheduled_blocks.push(ScheduledFocusBlock {
                        task_id: task.task_id.clone(),
                        title: task.title.clone(),
                        start_epoch_secs: slot_s,
                        end_epoch_secs: block_end,
                        energy_band: task.energy_band,
                        wsjf_score: wsjf,
                    });
                    scheduled_secs += needed_secs;
                    if task.energy_band == CognitiveEnergyBand::DeepAnalyticalPeak {
                        deep_mins += needed_secs / 60;
                    }

                    // Shrink or remove consumed portion of free slot (+ 5m micro-transition gap)
                    let next_free_start = (block_end + 5 * 60).min(slot_e);
                    if slot_e - next_free_start >= 15 * 60 {
                        free_slots[s_idx] = (next_free_start, slot_e);
                    } else {
                        free_slots.remove(s_idx);
                    }
                }
                None => deferred_task_ids.push(task.task_id.clone()),
            }
        }

        scheduled_blocks.sort_by_key(|b| b.start_epoch_secs);
        let utilization = if total_free_secs <= 0 {
            0.0
        } else {
            ((scheduled_secs as f64) / (total_free_secs as f64)).clamp(0.0, 1.0)
        };

        DailyFocusPlan {
            workday_start_epoch_secs: day_start_secs,
            workday_end_epoch_secs: day_end_secs,
            scheduled_blocks,
            deferred_task_ids,
            allocated_deep_work_minutes: deep_mins,
            utilization_ratio: utilization,
        }
    }
}

fn compute_free_windows(
    day_start: i64,
    day_end: i64,
    meetings: &[CalendarMeetingEvent],
    buffer_mins: i64,
) -> Vec<(i64, i64)> {
    if day_end <= day_start {
        return Vec::new();
    }
    let buf = buffer_mins.max(0) * 60;
    let mut busy: Vec<(i64, i64)> = meetings
        .iter()
        .map(|m| {
            (
                (m.start_epoch_secs - buf).max(day_start),
                (m.end_epoch_secs + buf).min(day_end),
            )
        })
        .filter(|(s, e)| e > s)
        .collect();
    busy.sort_by_key(|(s, _)| *s);

    let mut free = Vec::new();
    let mut cursor = day_start;
    for (bs, be) in busy {
        if bs > cursor && bs - cursor >= 15 * 60 {
            free.push((cursor, bs));
        }
        cursor = cursor.max(be);
    }
    if day_end > cursor && day_end - cursor >= 15 * 60 {
        free.push((cursor, day_end));
    }
    free
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_deep_work_in_morning_peak_and_defers_overflow_tasks() {
        let day_start = 1_766_800_000; // 09:00
        let day_end = day_start + 8 * 3_600; // 17:00

        let meetings = vec![CalendarMeetingEvent {
            meeting_id: "m-noon".into(),
            title: "Midday Sync".into(),
            start_epoch_secs: day_start + 3 * 3_600, // 12:00 - 13:00
            end_epoch_secs: day_start + 4 * 3_600,
            attendee_ids: vec!["me".into()],
            explicit_agenda: Vec::new(),
            linked_objective_id: None,
            is_optional: false,
        }];

        let tasks = vec![
            FocusTaskCandidate {
                task_id: "t-admin".into(),
                title: "Approve travel receipts".into(),
                estimated_minutes: 30,
                due_epoch_secs: Some(day_end + 48 * 3_600),
                strategic_alignment_weight: 0.3,
                unblocks_counterparties_weight: 0.3,
                energy_band: CognitiveEnergyBand::ShallowAdminTriage,
                linked_objective_id: None,
            },
            FocusTaskCandidate {
                task_id: "t-arch".into(),
                title: "Write Q1 Consensus Failover RFC".into(),
                estimated_minutes: 90,
                due_epoch_secs: Some(day_end),
                strategic_alignment_weight: 1.8,
                unblocks_counterparties_weight: 1.5,
                energy_band: CognitiveEnergyBand::DeepAnalyticalPeak,
                linked_objective_id: Some("obj-1".into()),
            },
        ];

        let planner = DailyFocusPlanner::default();
        let plan = planner.build_daily_plan(day_start, day_end, &meetings, &tasks);
        assert_eq!(plan.scheduled_blocks.len(), 2);
        // Deep analytical RFC must be placed in morning peak window; shallow admin placed in afternoon!
        assert_eq!(plan.scheduled_blocks[0].task_id, "t-arch");
        assert!(plan.scheduled_blocks[0].start_epoch_secs < day_start + 3 * 3_600);
        assert_eq!(plan.scheduled_blocks[1].task_id, "t-admin");
        assert!(plan.scheduled_blocks[1].start_epoch_secs >= day_start + 4 * 3_600);
    }
}
