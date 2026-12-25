//! Calendar Conflict Analyzer, Buffer/Holiday/Quiet-Hours Guard, and Ranked Free-Slot Recommender
//! evaluating candidate `aumn-hub` meeting proposals against live `aumn-cal` schedules.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use crate::cal_client::CalendarEvent;
use crate::trilogy_federation::transport::{CalFreeSlot, CalWorkdayEntry};

const MINUTE_MS: i64 = 60_000;

/// Severity classification of a candidate meeting window against existing `aumn-cal` commitments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictSeverity {
    /// Zero overlaps, respects buffers, falls within working hours on an active workday.
    Clean,
    /// Falls on an off-day / holiday or outside preferred working hours, though no hard overlap.
    OffHoursOrHoliday,
    /// No direct overlap, but violates the configured inter-meeting prep/travel buffer window.
    BufferSqueeze,
    /// Overlaps only with unconfirmed `tentative` proposals.
    SoftTentativeOverlap,
    /// Directly overlaps one or more `confirmed` timed events or protected focus blocks.
    HardConfirmedConflict,
}

impl ConflictSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::OffHoursOrHoliday => "off_hours_or_holiday",
            Self::BufferSqueeze => "buffer_squeeze",
            Self::SoftTentativeOverlap => "soft_tentative_overlap",
            Self::HardConfirmedConflict => "hard_confirmed_conflict",
        }
    }

    pub const fn requires_user_arbitration(self) -> bool {
        matches!(
            self,
            Self::SoftTentativeOverlap | Self::HardConfirmedConflict
        )
    }
}

/// Detail of a single colliding or buffer-squeezing existing `aumn-cal` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollidingEventSummary {
    pub event_id: String,
    pub title: String,
    pub status: String,
    pub category: String,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    /// Positive when directly overlapping; `0` when adjacent / violating buffer only.
    pub overlap_mins: i64,
    pub gap_mins: i64,
}

/// Ranked alternative free slot recommended when a candidate meeting window conflicts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecommendedSlot {
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    pub local_label: String,
    /// Composite utility score (`0.0..=1.0`) combining proximity to requested time, circadian
    /// meeting hours, and boundary-packing defragmentation (preserving contiguous focus blocks!).
    pub score: f64,
    pub shift_from_requested_mins: i64,
    pub rationale: String,
}

/// Full conflict & alternative-slot assessment for a candidate event window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleConflictReport {
    pub requested_start_ms: i64,
    pub requested_end_ms: i64,
    pub timezone: String,
    pub severity: ConflictSeverity,
    pub colliding_events: Vec<CollidingEventSummary>,
    pub total_confirmed_overlap_mins: i64,
    pub holiday_warning: Option<String>,
    pub off_hours_warning: Option<String>,
    pub recommended_alternatives: Vec<RecommendedSlot>,
}

/// Policy parameters governing conflict detection and free-slot ranking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictAnalyzerConfig {
    /// Minimum buffer required before and after confirmed meetings (default: `10` minutes).
    pub inter_meeting_buffer_mins: i64,
    /// Additional travel buffer when consecutive meetings have distinct physical locations (default: `20` mins).
    pub physical_travel_buffer_mins: i64,
    /// Preferred local workday start minute-of-day (default: `09:00` = `540`).
    pub workday_start_min_of_day: i32,
    /// Preferred local workday end minute-of-day (default: `18:30` = `1110`).
    pub workday_end_min_of_day: i32,
    /// Maximum alternative slots returned when conflicts exist (default: `4`).
    pub max_recommendations: usize,
    /// Candidate slot step granularity in minutes (default: `30`).
    pub slot_step_mins: i64,
}

impl Default for ConflictAnalyzerConfig {
    fn default() -> Self {
        Self {
            inter_meeting_buffer_mins: 10,
            physical_travel_buffer_mins: 20,
            workday_start_min_of_day: 9 * 60,
            workday_end_min_of_day: 18 * 60 + 30,
            max_recommendations: 4,
            slot_step_mins: 30,
        }
    }
}

/// Deterministic conflict & alternative-slot analyzer over `aumn-cal` schedule snapshots.
#[derive(Debug, Clone, Default)]
pub struct ScheduleConflictAnalyzer {
    cfg: ConflictAnalyzerConfig,
}

impl ScheduleConflictAnalyzer {
    pub fn new(cfg: ConflictAnalyzerConfig) -> Self {
        Self { cfg }
    }

    pub fn config(&self) -> &ConflictAnalyzerConfig {
        &self.cfg
    }

    /// Analyze `[candidate_start_ms, candidate_end_ms]` (ignoring `exclude_event_id` when evaluating
    /// an in-place patch of an already-materialized draft event!) and rank alternative free slots.
    #[allow(clippy::too_many_arguments)]
    pub fn analyze(
        &self,
        candidate_start_ms: i64,
        candidate_end_ms: i64,
        all_day: bool,
        candidate_physical_location: Option<&str>,
        exclude_event_id: Option<&str>,
        timezone_name: &str,
        existing_events: &[CalendarEvent],
        workdays: &[CalWorkdayEntry],
        available_free_slots: Option<&[CalFreeSlot]>,
    ) -> ScheduleConflictReport {
        let tz = TimeZone::get(timezone_name).unwrap_or(TimeZone::UTC);
        let eff_end_ms = candidate_end_ms.max(candidate_start_ms + 15 * MINUTE_MS);

        if all_day {
            return ScheduleConflictReport {
                requested_start_ms: candidate_start_ms,
                requested_end_ms: eff_end_ms,
                timezone: timezone_name.to_owned(),
                severity: ConflictSeverity::Clean,
                colliding_events: Vec::new(),
                total_confirmed_overlap_mins: 0,
                holiday_warning: check_holiday_label(candidate_start_ms, &tz, workdays),
                off_hours_warning: None,
                recommended_alternatives: Vec::new(),
            };
        }

        let mut colliding = Vec::new();
        let mut confirmed_overlap_mins = 0i64;
        let mut saw_confirmed_overlap = false;
        let mut saw_tentative_overlap = false;
        let mut saw_buffer_squeeze = false;

        for ev in existing_events {
            if ev.all_day || ev.status == "cancelled" || ev.status == "dismissed" {
                continue;
            }
            if exclude_event_id.is_some_and(|ex| ex == ev.id) {
                continue;
            }

            let overlap_start = candidate_start_ms.max(ev.start_at_ms);
            let overlap_end = eff_end_ms.min(ev.end_at_ms);

            if overlap_end > overlap_start {
                let ov_mins = ((overlap_end - overlap_start) + MINUTE_MS - 1) / MINUTE_MS;
                if ev.status == "confirmed" {
                    saw_confirmed_overlap = true;
                    confirmed_overlap_mins += ov_mins;
                } else {
                    saw_tentative_overlap = true;
                }
                colliding.push(CollidingEventSummary {
                    event_id: ev.id.clone(),
                    title: ev.title.clone(),
                    status: ev.status.clone(),
                    category: ev.category.clone(),
                    start_at_ms: ev.start_at_ms,
                    end_at_ms: ev.end_at_ms,
                    overlap_mins: ov_mins,
                    gap_mins: 0,
                });
                continue;
            }

            // Check inter-meeting prep / physical travel buffer!
            let gap_ms = if ev.end_at_ms <= candidate_start_ms {
                candidate_start_ms - ev.end_at_ms
            } else {
                ev.start_at_ms - eff_end_ms
            };
            let distinct_physical = match (
                candidate_physical_location.filter(|l| !l.starts_with("http")),
                ev.location.as_deref().filter(|l| !l.starts_with("http")),
            ) {
                (Some(a), Some(b)) => !a.eq_ignore_ascii_case(b),
                _ => false,
            };
            let required_buf_mins = if distinct_physical {
                self.cfg.inter_meeting_buffer_mins + self.cfg.physical_travel_buffer_mins
            } else {
                self.cfg.inter_meeting_buffer_mins
            };
            let gap_mins = gap_ms / MINUTE_MS;
            if ev.status == "confirmed" && gap_mins < required_buf_mins {
                saw_buffer_squeeze = true;
                colliding.push(CollidingEventSummary {
                    event_id: ev.id.clone(),
                    title: ev.title.clone(),
                    status: ev.status.clone(),
                    category: ev.category.clone(),
                    start_at_ms: ev.start_at_ms,
                    end_at_ms: ev.end_at_ms,
                    overlap_mins: 0,
                    gap_mins,
                });
            }
        }

        let holiday_warning = check_holiday_label(candidate_start_ms, &tz, workdays);
        let off_hours_warning = check_off_hours_label(
            candidate_start_ms,
            eff_end_ms,
            &tz,
            self.cfg.workday_start_min_of_day,
            self.cfg.workday_end_min_of_day,
        );

        let severity = if saw_confirmed_overlap {
            ConflictSeverity::HardConfirmedConflict
        } else if saw_tentative_overlap {
            ConflictSeverity::SoftTentativeOverlap
        } else if saw_buffer_squeeze {
            ConflictSeverity::BufferSqueeze
        } else if holiday_warning.is_some() || off_hours_warning.is_some() {
            ConflictSeverity::OffHoursOrHoliday
        } else {
            ConflictSeverity::Clean
        };

        let recommended_alternatives = if severity != ConflictSeverity::Clean {
            let duration_ms = eff_end_ms - candidate_start_ms;
            let synthesized_gaps;
            let slots: &[CalFreeSlot] = match available_free_slots {
                Some(s) => s,
                None => {
                    synthesized_gaps = synthesize_free_slots_from_events(
                        candidate_start_ms - 6 * 3_600_000,
                        candidate_start_ms + 72 * 3_600_000,
                        duration_ms,
                        exclude_event_id,
                        existing_events,
                    );
                    &synthesized_gaps
                }
            };
            self.rank_alternative_slots(
                candidate_start_ms,
                duration_ms,
                &tz,
                workdays,
                slots,
            )
        } else {
            Vec::new()
        };

        ScheduleConflictReport {
            requested_start_ms: candidate_start_ms,
            requested_end_ms: eff_end_ms,
            timezone: timezone_name.to_owned(),
            severity,
            colliding_events: colliding,
            total_confirmed_overlap_mins: confirmed_overlap_mins,
            holiday_warning,
            off_hours_warning,
            recommended_alternatives,
        }
    }

    fn rank_alternative_slots(
        &self,
        requested_start_ms: i64,
        duration_ms: i64,
        tz: &TimeZone,
        workdays: &[CalWorkdayEntry],
        free_slots: &[CalFreeSlot],
    ) -> Vec<RecommendedSlot> {
        let buf_ms = self.cfg.inter_meeting_buffer_mins.max(0) * MINUTE_MS;
        let step_ms = self.cfg.slot_step_mins.clamp(15, 120) * MINUTE_MS;
        let mut candidates = Vec::new();

        for gap in free_slots {
            let usable_start = gap.start_at_ms + buf_ms;
            let usable_end = gap.end_at_ms - buf_ms;
            if usable_end - usable_start < duration_ms {
                continue;
            }
            // Align candidate start onto clean 15/30-minute clock boundaries.
            let mut cursor = ((usable_start + step_ms - 1) / step_ms) * step_ms;
            if cursor < usable_start {
                cursor = usable_start;
            }
            while cursor + duration_ms <= usable_end {
                let end_ms = cursor + duration_ms;
                if let Some(scored) = self.score_candidate_window(
                    cursor,
                    end_ms,
                    requested_start_ms,
                    gap,
                    tz,
                    workdays,
                ) {
                    candidates.push(scored);
                }
                cursor += step_ms;
            }
        }

        candidates.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.shift_from_requested_mins.abs().cmp(&b.shift_from_requested_mins.abs()))
        });

        // Deduplicate candidates spaced closer than duration_ms so alternatives offer genuine variety!
        let mut chosen: Vec<RecommendedSlot> = Vec::with_capacity(self.cfg.max_recommendations);
        for cand in candidates {
            if chosen.len() >= self.cfg.max_recommendations {
                break;
            }
            let too_close = chosen
                .iter()
                .any(|c| (c.start_at_ms - cand.start_at_ms).abs() < duration_ms.max(30 * MINUTE_MS));
            if !too_close {
                chosen.push(cand);
            }
        }
        chosen
    }

    fn score_candidate_window(
        &self,
        start_ms: i64,
        end_ms: i64,
        requested_start_ms: i64,
        enclosing_gap: &CalFreeSlot,
        tz: &TimeZone,
        workdays: &[CalWorkdayEntry],
    ) -> Option<RecommendedSlot> {
        let start_z = Timestamp::from_millisecond(start_ms).ok()?.to_zoned(tz.clone());
        let end_z = Timestamp::from_millisecond(end_ms).ok()?.to_zoned(tz.clone());
        if start_z.date() != end_z.date() {
            return None;
        }
        if check_holiday_label(start_ms, tz, workdays).is_some() {
            return None;
        }

        let start_mod = i32::from(start_z.hour()) * 60 + i32::from(start_z.minute());
        let end_mod = i32::from(end_z.hour()) * 60 + i32::from(end_z.minute());
        if start_mod < self.cfg.workday_start_min_of_day || end_mod > self.cfg.workday_end_min_of_day {
            return None;
        }

        // 1. Proximity score (exponential decay over hours away from requested time).
        let shift_mins = (start_ms - requested_start_ms) / MINUTE_MS;
        let abs_hours = (shift_mins.abs() as f64) / 60.0;
        let proximity_score = 1.0 / (1.0 + abs_hours / 6.0);

        // 2. Circadian productivity fit (prefer 10:00..11:30 & 14:00..17:00; slight dip during 12:00..13:30 lunch).
        let circadian_score = if (12 * 60..13 * 60 + 30).contains(&start_mod) {
            0.55
        } else if (10 * 60..=11 * 60 + 30).contains(&start_mod) || (14 * 60..=16 * 60 + 30).contains(&start_mod) {
            1.0
        } else {
            0.82
        };

        // 3. Defragmentation / boundary-packing score (prefer hugging the start or end of a large free gap
        //    rather than slicing a 3-hour deep-work block right down the middle!).
        let left_slack = (start_ms - enclosing_gap.start_at_ms).max(0);
        let right_slack = (enclosing_gap.end_at_ms - end_ms).max(0);
        let min_edge_slack_mins = (left_slack.min(right_slack)) / MINUTE_MS;
        let packing_score = if min_edge_slack_mins <= 20 { 1.0 } else { 0.72 };

        let total_score = (proximity_score * 0.50 + circadian_score * 0.30 + packing_score * 0.20).clamp(0.0, 1.0);
        let local_label = format!(
            "{:04}-{:02}-{:02} {:02}:{:02}–{:02}:{:02}",
            start_z.year(),
            start_z.month() as u8,
            start_z.day(),
            start_z.hour(),
            start_z.minute(),
            end_z.hour(),
            end_z.minute()
        );
        let rationale = if min_edge_slack_mins <= 20 {
            format!("conflict-free workday slot ({:+}m from requested, preserves deep-work block)", shift_mins)
        } else {
            format!("conflict-free workday slot ({:+}m from requested)", shift_mins)
        };

        Some(RecommendedSlot {
            start_at_ms: start_ms,
            end_at_ms: end_ms,
            local_label,
            score: (total_score * 1000.0).round() / 1000.0,
            shift_from_requested_mins: shift_mins,
            rationale,
        })
    }
}

/// Synthesize maximal free-slot gaps directly from a slice of `CalendarEvent`s when `/v1/free-slots`
/// was not pre-fetched.
pub fn synthesize_free_slots_from_events(
    window_from_ms: i64,
    window_to_ms: i64,
    min_duration_ms: i64,
    exclude_event_id: Option<&str>,
    events: &[CalendarEvent],
) -> Vec<CalFreeSlot> {
    if window_to_ms <= window_from_ms {
        return Vec::new();
    }
    let mut busy: Vec<(i64, i64)> = events
        .iter()
        .filter(|e| {
            !e.all_day
                && e.status == "confirmed"
                && !exclude_event_id.is_some_and(|ex| ex == e.id)
                && e.end_at_ms > window_from_ms
                && e.start_at_ms < window_to_ms
        })
        .map(|e| (e.start_at_ms.max(window_from_ms), e.end_at_ms.min(window_to_ms)))
        .collect();
    busy.sort_unstable_by_key(|b| b.0);

    let mut slots = Vec::new();
    let mut cursor = window_from_ms;
    for (b_start, b_end) in busy {
        if b_start > cursor && b_start - cursor >= min_duration_ms {
            slots.push(CalFreeSlot { start_at_ms: cursor, end_at_ms: b_start });
        }
        cursor = cursor.max(b_end);
    }
    if window_to_ms > cursor && window_to_ms - cursor >= min_duration_ms {
        slots.push(CalFreeSlot { start_at_ms: cursor, end_at_ms: window_to_ms });
    }
    slots
}

fn check_holiday_label(ts_ms: i64, tz: &TimeZone, workdays: &[CalWorkdayEntry]) -> Option<String> {
    let z = Timestamp::from_millisecond(ts_ms).ok()?.to_zoned(tz.clone());
    let date_str = z.date().to_string();
    if let Some(entry) = workdays.iter().find(|w| w.date == date_str) {
        if entry.off_day {
            return Some(format!("official holiday `{}` ({date_str})", entry.name));
        }
        return None; // Explicit make-up workday (`调休上班`) overrides weekend!
    }
    if matches!(z.weekday(), jiff::civil::Weekday::Saturday | jiff::civil::Weekday::Sunday) {
        return Some(format!("weekend ({date_str})"));
    }
    None
}

fn check_off_hours_label(
    start_ms: i64,
    end_ms: i64,
    tz: &TimeZone,
    work_start_mod: i32,
    work_end_mod: i32,
) -> Option<String> {
    let sz = Timestamp::from_millisecond(start_ms).ok()?.to_zoned(tz.clone());
    let ez = Timestamp::from_millisecond(end_ms).ok()?.to_zoned(tz.clone());
    let s_mod = i32::from(sz.hour()) * 60 + i32::from(sz.minute());
    let e_mod = i32::from(ez.hour()) * 60 + i32::from(ez.minute());
    if s_mod < work_start_mod || e_mod > work_end_mod || sz.date() != ez.date() {
        return Some(format!(
            "outside working hours ({:02}:{:02}–{:02}:{:02})",
            sz.hour(),
            sz.minute(),
            ez.hour(),
            ez.minute()
        ));
    }
    None
}
