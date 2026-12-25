//! Pre-Meeting Readiness Verifier, Prep-Block Slot Planner, and Hygiene Guard (`MeetingReadinessPlanner`).
//!
//! Audits upcoming `aumn-cal` meetings (`T-24h` .. `T-30m`) for operational gaps before attendees join:
//! - Missing conference join URL on multi-party or remote meetings
//! - Unconfirmed `tentative` proposals approaching start time (`< 120m` warning)
//! - Zero-buffer back-to-back preceding meeting chains causing late arrival risk
//! - Overdue or due-before-meeting `CalTodo`s linked to the event or its active `CalGoal`
//! - Recommends (and optionally materializes) a 15–30 minute `[Prep]` focus block in an open slot
//!   prior to the meeting!

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use crate::cal_client::{CalTodo, CalendarEvent, DirectCalendarRequest};
use crate::tools::format_ms_in_tz;
use crate::trilogy_federation::inbox_to_cal::{
    DraftProposalCluster, bilingual_jaccard_similarity, synthesize_free_slots_from_events,
};
use crate::trilogy_federation::transport::CalFreeSlot;

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

/// Specific readiness hazard or missing prerequisite detected ahead of an upcoming meeting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "gap_kind", rename_all = "snake_case")]
pub enum ReadinessGap {
    MissingJoinCoordinates {
        suggestion: String,
    },
    MissingAgendaDescription {
        suggestion: String,
    },
    UnconfirmedNearStart {
        minutes_remaining: i64,
    },
    BackToBackPrecedingChain {
        preceding_event_id: String,
        preceding_title: String,
        chain_depth: usize,
    },
    IncompletePreMeetingTodo {
        todo_id: String,
        todo_title: String,
        is_overdue: bool,
    },
}

impl ReadinessGap {
    pub const fn severity_weight(&self) -> u32 {
        match self {
            Self::UnconfirmedNearStart { .. } => 35,
            Self::IncompletePreMeetingTodo { is_overdue: true, .. } => 30,
            Self::MissingJoinCoordinates { .. } => 25,
            Self::IncompletePreMeetingTodo { is_overdue: false, .. } => 20,
            Self::BackToBackPrecedingChain { .. } => 15,
            Self::MissingAgendaDescription { .. } => 10,
        }
    }
}

/// Candidate pre-meeting preparation focus block carved from confirmed free slots earlier that day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuggestedPrepBlock {
    pub title: String,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    pub duration_mins: i64,
    pub local_label: String,
    pub checklist_markdown: String,
}

impl SuggestedPrepBlock {
    /// Convert into a `DirectCalendarRequest` so the lifecycle engine or agent tool can book the
    /// prep block directly into `aumn-cal` (`POST /v1/events`).
    pub fn to_direct_calendar_request(
        &self,
        target_event_id: &str,
        timezone: &str,
    ) -> DirectCalendarRequest {
        DirectCalendarRequest {
            external_id: Some(format!("trilogy_prep:{target_event_id}")),
            title: self.title.clone(),
            description: Some(self.checklist_markdown.clone()),
            location: None,
            category: "focus".to_owned(),
            event_kind: "span".to_owned(),
            all_day: false,
            start_at_ms: self.start_at_ms,
            end_at_ms: self.end_at_ms,
            timezone: timezone.to_owned(),
            reminders_minutes: vec![5],
        }
    }
}

/// Readiness audit & prep-block plan for a single upcoming `CalendarEvent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingReadinessAudit {
    pub event_id: String,
    pub event_title: String,
    pub start_at_ms: i64,
    pub minutes_until_start: i64,
    /// Readiness score `0..=100` (`100` = fully prepared with coordinates, agenda, buffer, and clean todos).
    pub readiness_score: u8,
    pub needs_prep_block: bool,
    pub gaps: Vec<ReadinessGap>,
    pub suggested_prep_block: Option<SuggestedPrepBlock>,
}

/// Tunable policy parameters for [`MeetingReadinessPlanner`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadinessPlannerConfig {
    /// Minutes before start below which a `tentative` status triggers `UnconfirmedNearStart` (default: `120`).
    pub unconfirmed_warn_within_mins: i64,
    /// Desired prep block duration in minutes when gaps or pre-work exist (default: `20`).
    pub prep_block_duration_mins: i64,
    /// Maximum hours prior to the meeting within which to place a prep block (default: `6`).
    pub prep_lookback_hours: i64,
    /// Local workday start minute-of-day (`08:30` = `510`) for prep block placement.
    pub prep_earliest_min_of_day: i32,
}

impl Default for ReadinessPlannerConfig {
    fn default() -> Self {
        Self {
            unconfirmed_warn_within_mins: 120,
            prep_block_duration_mins: 20,
            prep_lookback_hours: 6,
            prep_earliest_min_of_day: 8 * 60 + 30,
        }
    }
}

/// Audits upcoming meetings for operational readiness and plans pre-meeting focus blocks.
#[derive(Debug, Clone, Default)]
pub struct MeetingReadinessPlanner {
    cfg: ReadinessPlannerConfig,
}

impl MeetingReadinessPlanner {
    pub fn new(cfg: ReadinessPlannerConfig) -> Self {
        Self { cfg }
    }

    pub fn config(&self) -> &ReadinessPlannerConfig {
        &self.cfg
    }

    /// Run a comprehensive readiness audit on `target_event` against the surrounding day's events and open todos.
    pub fn audit_event(
        &self,
        target_event: &CalendarEvent,
        linked_cluster: Option<&DraftProposalCluster>,
        day_events: &[CalendarEvent],
        open_todos: &[CalTodo],
        explicit_free_slots: Option<&[CalFreeSlot]>,
        now_ms: i64,
    ) -> MeetingReadinessAudit {
        let mins_until = (target_event.start_at_ms - now_ms) / MINUTE_MS;
        let mut gaps = Vec::new();

        // 1. Check unconfirmed tentative status approaching start time.
        if target_event.status == "tentative"
            && mins_until <= self.cfg.unconfirmed_warn_within_mins
            && mins_until >= -15
        {
            gaps.push(ReadinessGap::UnconfirmedNearStart {
                minutes_remaining: mins_until.max(0),
            });
        }

        // 2. Check join coordinates (location or conference link) for non-focus meetings.
        let is_focus_or_solo = matches!(
            target_event.category.as_str(),
            "focus" | "personal" | "reminder"
        ) || target_event.title.starts_with("[Prep]");
        let has_location = target_event
            .location
            .as_deref()
            .is_some_and(|l| !l.trim().is_empty())
            || linked_cluster
                .and_then(|c| c.conference_url.as_deref())
                .is_some_and(|u| !u.trim().is_empty())
            || target_event.description.contains("https://");

        if !is_focus_or_solo && !target_event.all_day && !has_location {
            gaps.push(ReadinessGap::MissingJoinCoordinates {
                suggestion: "Add a Zoom/Meet/Feishu link or room name before T-15m".to_owned(),
            });
        }

        // 3. Check agenda description presence for meetings >= 45m.
        let duration_mins = (target_event.end_at_ms - target_event.start_at_ms) / MINUTE_MS;
        if !is_focus_or_solo
            && duration_mins >= 45
            && target_event.description.trim().chars().count() < 12
        {
            gaps.push(ReadinessGap::MissingAgendaDescription {
                suggestion: "Add 2-3 agenda bullets or desired decision outcomes".to_owned(),
            });
        }

        // 4. Detect zero-buffer back-to-back preceding chain (`gap <= 5 mins`).
        let (chain_depth, immediate_prev) = measure_preceding_chain(target_event, day_events);
        if chain_depth >= 1
            && let Some(prev) = immediate_prev
        {
            gaps.push(ReadinessGap::BackToBackPrecedingChain {
                preceding_event_id: prev.id.clone(),
                preceding_title: prev.title.clone(),
                chain_depth,
            });
        }

        // 5. Check open `CalTodo`s linked to this event or strongly matching its topic due before meeting end.
        let corpus = format!("{} {}", target_event.title, target_event.description);
        for td in open_todos.iter().filter(|t| t.status == "todo") {
            let direct_link = td.scheduled_event_id.as_deref() == Some(target_event.id.as_str());
            let due_before_end = td.due_at_ms.is_some_and(|due| due <= target_event.end_at_ms);
            let topic_hit = due_before_end && bilingual_jaccard_similarity(&corpus, &td.title) >= 0.25;

            if direct_link || topic_hit {
                let is_overdue = td.due_at_ms.is_some_and(|due| due < now_ms);
                gaps.push(ReadinessGap::IncompletePreMeetingTodo {
                    todo_id: td.id.clone(),
                    todo_title: td.title.clone(),
                    is_overdue,
                });
            }
        }

        let penalty: u32 = gaps.iter().map(ReadinessGap::severity_weight).sum();
        let readiness_score = (100u32.saturating_sub(penalty.min(95))) as u8;

        let already_has_prep = day_events.iter().any(|e| {
            e.status != "cancelled"
                && (e.external_id.as_deref() == Some(&format!("trilogy_prep:{}", target_event.id))
                    || (e.title.contains("[Prep]") && e.title.contains(&target_event.title)))
        });

        let needs_prep_block = !is_focus_or_solo
            && !target_event.all_day
            && !already_has_prep
            && mins_until >= 30
            && (!gaps.is_empty() || duration_mins >= 60);

        let suggested_prep_block = if needs_prep_block {
            self.find_optimal_prep_slot(
                target_event,
                &gaps,
                day_events,
                explicit_free_slots,
                now_ms,
            )
        } else {
            None
        };

        MeetingReadinessAudit {
            event_id: target_event.id.clone(),
            event_title: target_event.title.clone(),
            start_at_ms: target_event.start_at_ms,
            minutes_until_start: mins_until,
            readiness_score,
            needs_prep_block,
            gaps,
            suggested_prep_block,
        }
    }

    fn find_optimal_prep_slot(
        &self,
        target: &CalendarEvent,
        gaps: &[ReadinessGap],
        day_events: &[CalendarEvent],
        explicit_free_slots: Option<&[CalFreeSlot]>,
        now_ms: i64,
    ) -> Option<SuggestedPrepBlock> {
        let prep_dur_ms = self.cfg.prep_block_duration_mins.clamp(15, 60) * MINUTE_MS;
        let window_start = now_ms.max(
            target
                .start_at_ms
                .saturating_sub(self.cfg.prep_lookback_hours.max(1) * HOUR_MS),
        );
        // Leave a 5-minute breather right before the meeting starts.
        let window_end = target.start_at_ms.saturating_sub(5 * MINUTE_MS);
        if window_end - window_start < prep_dur_ms {
            return None;
        }

        let synthesized;
        let slots: &[CalFreeSlot] = match explicit_free_slots {
            Some(s) => s,
            None => {
                synthesized = synthesize_free_slots_from_events(
                    window_start,
                    window_end,
                    prep_dur_ms,
                    None,
                    day_events,
                );
                &synthesized
            }
        };

        let tz = TimeZone::get(&target.timezone).unwrap_or(TimeZone::UTC);

        // Prefer the latest eligible slot closest to `target.start_at_ms` so context stays fresh in memory!
        let mut best_range: Option<(i64, i64)> = None;
        for slot in slots {
            let s = slot.start_at_ms.max(window_start);
            let e = slot.end_at_ms.min(window_end);
            if e - s < prep_dur_ms {
                continue;
            }
            let candidate_end = e;
            let candidate_start = candidate_end - prep_dur_ms;
            if let Ok(ts) = Timestamp::from_millisecond(candidate_start) {
                let z = ts.to_zoned(tz.clone());
                let mod_mins = i32::from(z.hour()) * 60 + i32::from(z.minute());
                if mod_mins < self.cfg.prep_earliest_min_of_day {
                    continue;
                }
            }
            if best_range.is_none_or(|(prev_s, _)| candidate_start > prev_s) {
                best_range = Some((candidate_start, candidate_end));
            }
        }

        let (p_start, p_end) = best_range?;
        let local_label = format!(
            "{}–{}",
            format_ms_in_tz(p_start, &target.timezone),
            format_ms_in_tz(p_end, &target.timezone)
                .split_whitespace()
                .last()
                .unwrap_or("")
        );

        let mut checklist = format!("Prep checklist for `{}`:\n", target.title);
        if gaps.is_empty() {
            checklist.push_str("- [ ] Review participant open threads & goal milestones\n");
        } else {
            for g in gaps {
                match g {
                    ReadinessGap::MissingJoinCoordinates { suggestion } => {
                        checklist.push_str(&format!("- [ ] {suggestion}\n"));
                    }
                    ReadinessGap::MissingAgendaDescription { suggestion } => {
                        checklist.push_str(&format!("- [ ] {suggestion}\n"));
                    }
                    ReadinessGap::UnconfirmedNearStart { minutes_remaining } => {
                        checklist.push_str(&format!(
                            "- [ ] Confirm or decline tentative invite ({minutes_remaining}m left)\n"
                        ));
                    }
                    ReadinessGap::BackToBackPrecedingChain { preceding_title, .. } => {
                        checklist.push_str(&format!(
                            "- [ ] Wrap `{preceding_title}` 5m early to avoid joining late\n"
                        ));
                    }
                    ReadinessGap::IncompletePreMeetingTodo { todo_title, .. } => {
                        checklist.push_str(&format!("- [ ] Complete pre-read / todo: `{todo_title}`\n"));
                    }
                }
            }
        }

        Some(SuggestedPrepBlock {
            title: format!("[Prep] {}", target.title),
            start_at_ms: p_start,
            end_at_ms: p_end,
            duration_mins: (p_end - p_start) / MINUTE_MS,
            local_label,
            checklist_markdown: checklist,
        })
    }
}

fn measure_preceding_chain<'a>(
    target: &CalendarEvent,
    day_events: &'a [CalendarEvent],
) -> (usize, Option<&'a CalendarEvent>) {
    let mut timed: Vec<&CalendarEvent> = day_events
        .iter()
        .filter(|e| !e.all_day && e.status == "confirmed" && e.id != target.id)
        .collect();
    timed.sort_by_key(|e| e.end_at_ms);

    let mut depth = 0usize;
    let mut cursor_start = target.start_at_ms;
    let mut immediate_prev: Option<&CalendarEvent> = None;

    for ev in timed.into_iter().rev() {
        if ev.end_at_ms <= cursor_start && cursor_start - ev.end_at_ms <= 5 * MINUTE_MS {
            depth += 1;
            if immediate_prev.is_none() {
                immediate_prev = Some(ev);
            }
            cursor_start = ev.start_at_ms;
        }
    }
    (depth, immediate_prev)
}
