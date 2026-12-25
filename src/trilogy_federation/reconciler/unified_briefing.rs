//! Unified Trilogy 3-Service Morning & Evening Executive Briefing Compiler (`UnifiedBriefingCompiler`).
//!
//! Synthesizes:
//! - **`aumn-cal`**: Official workday / holiday classification (`休` / `调休上班`), confirmed day agenda,
//!   overlapping schedule conflicts, contiguous deep-work focus slots, due/overdue `CalTodo`s,
//!   active `CalGoal` progress, and tomorrow's first timed commitment
//! - **`aumn-hub`**: Unread backlog counts by source, VIP / `"priority"` threads requiring reply,
//!   and top active conversations
//! - **`aumn-agent`**: Active `ActiveGateStatus` (focus/DND), SLA breaches (`SlaFinding`),
//!   waiting-on counterparty commitments, tentative proposals awaiting confirmation, and 3-way drift health!

use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::drift_detector::DriftAuditReport;
use super::focus_dnd_sync::ActiveGateStatus;
use super::sla_escalator::SlaFinding;
use crate::cal_client::{CalGoal, CalTodo, CalendarEvent};
use crate::inbox_client::InboxEvent;
use crate::tools::format_ms_in_tz;
use crate::trilogy_federation::inbox_to_cal::{
    WaitingOnTrackerDraft, synthesize_free_slots_from_events,
};
use crate::trilogy_federation::transport::{
    AgentWakeupEnvelope, CalFreeSlot, CalWorkdayEntry, CausalTraceContext, HubConsumerBacklog,
    WakeupSeverity, WakeupTriggerKind,
};

const MINUTE_MS: i64 = 60_000;

/// Edition of the Unified Trilogy Executive Briefing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrilogyBriefingEdition {
    Morning,
    Evening,
}

impl TrilogyBriefingEdition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Morning => "morning",
            Self::Evening => "evening",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Morning => "Unified Trilogy Morning Briefing",
            Self::Evening => "Unified Trilogy Evening Wrap-Up",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefingAgendaItem {
    pub event_id: String,
    pub title: String,
    pub status: String,
    pub category: String,
    pub all_day: bool,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    pub local_window: String,
    pub location: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefingConflictPair {
    pub first_event_id: String,
    pub first_title: String,
    pub second_event_id: String,
    pub second_title: String,
    pub overlap_mins: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefingVipThreadItem {
    pub hub_event_id: i64,
    pub source: String,
    pub sender: String,
    pub subject_or_snippet: String,
    pub policy: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefingGoalProgress {
    pub goal_id: String,
    pub title: String,
    pub progress_pct: u8,
    pub target_date: Option<String>,
}

/// Complete 3-service synthesized executive briefing (`aumn-cal` + `aumn-hub` + `aumn-agent`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedTrilogyBriefing {
    pub briefing_id: String,
    pub edition: TrilogyBriefingEdition,
    pub civil_date: String,
    pub timezone: String,
    pub is_working_day: bool,
    pub workday_label: String,
    pub today_agenda: Vec<BriefingAgendaItem>,
    pub tentative_proposals_count: usize,
    pub schedule_conflicts: Vec<BriefingConflictPair>,
    pub focus_windows: Vec<CalFreeSlot>,
    pub total_focus_mins: i64,
    pub priority_todos: Vec<String>,
    pub completed_todos_today: usize,
    pub tomorrow_first_event: Option<BriefingAgendaItem>,
    pub active_goals: Vec<BriefingGoalProgress>,
    pub hub_unread_total: i64,
    pub hub_unread_by_source: Vec<(String, i64)>,
    pub hub_vip_highlights: Vec<BriefingVipThreadItem>,
    pub waiting_on_commitments: Vec<String>,
    pub sla_breaches: Vec<SlaFinding>,
    pub active_dnd_gate: ActiveGateStatus,
    pub drift_anomalies_count: usize,
    pub markdown: String,
    pub compact_mobile_digest: String,
    pub generated_at_ms: i64,
}

impl UnifiedTrilogyBriefing {
    pub fn to_wakeup_envelope(&self, trace: &CausalTraceContext) -> AgentWakeupEnvelope {
        let trigger_kind = match self.edition {
            TrilogyBriefingEdition::Morning => WakeupTriggerKind::MorningBriefing,
            TrilogyBriefingEdition::Evening => WakeupTriggerKind::EveningBriefing,
        };
        let severity = if !self.schedule_conflicts.is_empty() || !self.sla_breaches.is_empty() {
            WakeupSeverity::Urgent
        } else {
            WakeupSeverity::Info
        };
        let mut refs: Vec<String> = self
            .today_agenda
            .iter()
            .take(8)
            .map(|e| format!("event:{}", e.event_id))
            .collect();
        for vip in self.hub_vip_highlights.iter().take(6) {
            refs.push(format!("aumn-hub:{}", vip.hub_event_id));
        }

        AgentWakeupEnvelope {
            wakeup_id: format!("wk_brf_{}", Uuid::now_v7().simple()),
            dedup_key: format!("trilogy_briefing:{}:{}", self.edition.as_str(), self.civil_date),
            source_service: "aumn-agent".to_owned(),
            trigger_kind,
            severity,
            headline: format!("{} — {} ({})", self.edition.title(), self.civil_date, self.workday_label),
            markdown_summary: self.markdown.clone(),
            entity_refs: refs,
            payload: serde_json::to_value(self).unwrap_or_default(),
            created_at_ms: self.generated_at_ms,
            trace_context: Some(trace.clone()),
        }
    }
}

/// Inputs bundled for [`UnifiedBriefingCompiler::compile`].
pub struct BriefingSynthesisInputs<'a> {
    pub edition: TrilogyBriefingEdition,
    pub date_override: Option<&'a str>,
    pub timezone: &'a str,
    pub min_focus_window_mins: i64,
    pub cal_events: &'a [CalendarEvent],
    pub cal_workdays: &'a [CalWorkdayEntry],
    pub cal_todos: &'a [CalTodo],
    pub cal_goals: &'a [CalGoal],
    pub hub_backlog: Option<&'a HubConsumerBacklog>,
    pub hub_recent_events: &'a [InboxEvent],
    pub waiting_trackers: &'a [WaitingOnTrackerDraft],
    pub sla_findings: &'a [SlaFinding],
    pub dnd_gate: ActiveGateStatus,
    pub drift_report: Option<&'a DriftAuditReport>,
    pub now_ms: i64,
}

/// Compiler assembling Morning and Evening 3-service executive briefings.
#[derive(Debug, Clone, Default)]
pub struct UnifiedBriefingCompiler;

impl UnifiedBriefingCompiler {
    pub fn compile(&self, inp: BriefingSynthesisInputs<'_>) -> UnifiedTrilogyBriefing {
        let tz = TimeZone::get(inp.timezone).unwrap_or(TimeZone::UTC);
        let now_z = Timestamp::from_millisecond(inp.now_ms)
            .unwrap_or(Timestamp::UNIX_EPOCH)
            .to_zoned(tz.clone());

        let target_date = inp
            .date_override
            .and_then(|d| d.parse::<jiff::civil::Date>().ok())
            .unwrap_or_else(|| now_z.date());
        let next_date = target_date
            .tomorrow()
            .unwrap_or(target_date);
        let day_after = next_date.tomorrow().unwrap_or(next_date);

        let day_start_ms = target_date
            .at(0, 0, 0, 0)
            .to_zoned(tz.clone())
            .map(|z| z.timestamp().as_millisecond())
            .unwrap_or(inp.now_ms);
        let day_end_ms = next_date
            .at(0, 0, 0, 0)
            .to_zoned(tz.clone())
            .map(|z| z.timestamp().as_millisecond())
            .unwrap_or(day_start_ms + 86_400_000);
        let tomorrow_end_ms = day_after
            .at(0, 0, 0, 0)
            .to_zoned(tz.clone())
            .map(|z| z.timestamp().as_millisecond())
            .unwrap_or(day_end_ms + 86_400_000);

        let civil_date = target_date.to_string();
        let (is_working_day, workday_label) = classify_workday(target_date, inp.cal_workdays);

        // 1. Today's agenda & tentative proposal count + overlap conflicts.
        let mut today_agenda = Vec::new();
        let mut tentative_count = 0usize;
        for ev in inp.cal_events {
            if ev.status == "cancelled" || ev.status == "dismissed" {
                continue;
            }
            if ev.status == "tentative" {
                tentative_count += 1;
            }
            if ev.end_at_ms > day_start_ms && ev.start_at_ms < day_end_ms && ev.status == "confirmed" {
                today_agenda.push(format_agenda_item(ev, inp.timezone));
            }
        }
        today_agenda.sort_by_key(|e| (std::cmp::Reverse(e.all_day), e.start_at_ms));
        let schedule_conflicts = find_agenda_overlaps(&today_agenda);

        // 2. Focus windows between 09:00 and 19:00 local time.
        let focus_from = (day_start_ms + 9 * 3_600_000).min(day_end_ms);
        let focus_to = (day_start_ms + 19 * 3_600_000).min(day_end_ms);
        let min_focus_ms = inp.min_focus_window_mins.clamp(20, 240) * MINUTE_MS;
        let focus_windows = synthesize_free_slots_from_events(
            focus_from,
            focus_to,
            min_focus_ms,
            None,
            inp.cal_events,
        );
        let total_focus_mins: i64 = focus_windows.iter().map(|s| s.duration_mins()).sum();

        // 3. Tomorrow's first commitment (vital for Evening Wrap-Up).
        let tomorrow_first_event = inp
            .cal_events
            .iter()
            .filter(|e| {
                e.status == "confirmed"
                    && !e.all_day
                    && e.start_at_ms >= day_end_ms
                    && e.start_at_ms < tomorrow_end_ms
            })
            .min_by_key(|e| e.start_at_ms)
            .map(|ev| format_agenda_item(ev, inp.timezone));

        // 4. Priority open todos & today's completed count.
        let horizon_3d = target_date
            .checked_add(Span::new().days(3))
            .map(|d| d.to_string())
            .unwrap_or_else(|_| civil_date.clone());
        let mut priority_todos = Vec::new();
        let mut completed_todos_today = 0usize;

        for td in inp.cal_todos {
            if td.status == "done" {
                completed_todos_today += 1;
                continue;
            }
            if td.status != "todo" {
                continue;
            }
            let due_soon = td.due_at_ms.is_some_and(|at| at <= day_end_ms + 2 * 86_400_000)
                || td.due_date.as_ref().is_some_and(|d| d <= &horizon_3d);
            if td.priority <= 2 || due_soon {
                let due_str = td
                    .due_date
                    .clone()
                    .or_else(|| td.due_at_ms.map(|ms| format_ms_in_tz(ms, inp.timezone)))
                    .unwrap_or_else(|| "no due date".to_owned());
                priority_todos.push(format!("[P{}] {} (due: {})", td.priority, td.title, due_str));
            }
        }
        priority_todos.truncate(10);

        // 5. Active goals.
        let active_goals: Vec<BriefingGoalProgress> = inp
            .cal_goals
            .iter()
            .filter(|g| g.status == "active" || g.status == "in_progress")
            .take(6)
            .map(|g| BriefingGoalProgress {
                goal_id: g.id.clone(),
                title: g.title.clone(),
                progress_pct: g.progress_pct.unwrap_or(g.stats.computed_progress_pct),
                target_date: g.target_date.clone(),
            })
            .collect();

        // 6. `aumn-hub` backlog & VIP priority highlights.
        let (hub_unread_total, hub_unread_by_source) = match inp.hub_backlog {
            Some(b) => (
                b.unread_count,
                b.by_source
                    .iter()
                    .map(|s| (s.source.clone(), s.unread_count))
                    .collect(),
            ),
            None => (inp.hub_recent_events.len() as i64, Vec::new()),
        };

        let hub_vip_highlights: Vec<BriefingVipThreadItem> = inp
            .hub_recent_events
            .iter()
            .filter(|e| e.policy.as_deref() != Some("mute"))
            .filter(|e| {
                e.policy.as_deref() == Some("priority")
                    || e.body.to_lowercase().contains("urgent")
                    || e.body.contains("紧急")
            })
            .take(6)
            .map(|e| BriefingVipThreadItem {
                hub_event_id: e.id,
                source: e.source.clone(),
                sender: e
                    .sender_name
                    .as_deref()
                    .or(e.sender_id.as_deref())
                    .unwrap_or("unknown")
                    .to_owned(),
                subject_or_snippet: compact_line(
                    e.title.as_deref().unwrap_or(&e.body),
                    96,
                ),
                policy: e.policy.clone().unwrap_or_else(|| "normal".to_owned()),
            })
            .collect();

        let waiting_on_commitments: Vec<String> = inp
            .waiting_trackers
            .iter()
            .filter(|w| w.status == "active")
            .take(6)
            .map(|w| {
                format!(
                    "{} -> {} (SLA {})",
                    w.counterparty,
                    w.title,
                    format_ms_in_tz(w.sla_followup_at_ms, inp.timezone)
                )
            })
            .collect();

        let drift_count = inp.drift_report.map_or(0, |r| r.anomalies.len());

        let mut briefing = UnifiedTrilogyBriefing {
            briefing_id: format!("tbrf_{}_{}", inp.edition.as_str(), civil_date),
            edition: inp.edition,
            civil_date,
            timezone: inp.timezone.to_owned(),
            is_working_day,
            workday_label,
            today_agenda,
            tentative_proposals_count: tentative_count,
            schedule_conflicts,
            focus_windows,
            total_focus_mins,
            priority_todos,
            completed_todos_today,
            tomorrow_first_event,
            active_goals,
            hub_unread_total,
            hub_unread_by_source,
            hub_vip_highlights,
            waiting_on_commitments,
            sla_breaches: inp.sla_findings.to_vec(),
            active_dnd_gate: inp.dnd_gate,
            drift_anomalies_count: drift_count,
            markdown: String::new(),
            compact_mobile_digest: String::new(),
            generated_at_ms: inp.now_ms,
        };
        briefing.markdown = render_unified_markdown(&briefing);
        briefing.compact_mobile_digest = render_mobile_digest(&briefing);
        briefing
    }
}

fn classify_workday(date: jiff::civil::Date, workdays: &[CalWorkdayEntry]) -> (bool, String) {
    let ds = date.to_string();
    if let Some(entry) = workdays.iter().find(|w| w.date == ds) {
        return if entry.off_day {
            (false, format!("{} (休)", entry.name))
        } else {
            (true, format!("{} (调休上班)", entry.name))
        };
    }
    let weekend = matches!(
        date.weekday(),
        jiff::civil::Weekday::Saturday | jiff::civil::Weekday::Sunday
    );
    if weekend {
        (false, "Weekend (周末)".to_owned())
    } else {
        (true, "Workday (工作日)".to_owned())
    }
}

fn format_agenda_item(ev: &CalendarEvent, tz: &str) -> BriefingAgendaItem {
    let local_window = if ev.all_day {
        "All-Day".to_owned()
    } else {
        let s = format_ms_in_tz(ev.start_at_ms, tz);
        let e = format_ms_in_tz(ev.end_at_ms, tz);
        let e_clock = e.split_whitespace().last().unwrap_or(&e);
        format!("{s}–{e_clock}")
    };
    BriefingAgendaItem {
        event_id: ev.id.clone(),
        title: ev.title.clone(),
        status: ev.status.clone(),
        category: ev.category.clone(),
        all_day: ev.all_day,
        start_at_ms: ev.start_at_ms,
        end_at_ms: ev.end_at_ms,
        local_window,
        location: ev.location.clone(),
    }
}

fn find_agenda_overlaps(items: &[BriefingAgendaItem]) -> Vec<BriefingConflictPair> {
    let mut pairs = Vec::new();
    let timed: Vec<&BriefingAgendaItem> = items.iter().filter(|i| !i.all_day).collect();
    for i in 0..timed.len() {
        for j in (i + 1)..timed.len() {
            let a = timed[i];
            let b = timed[j];
            let ov_start = a.start_at_ms.max(b.start_at_ms);
            let ov_end = a.end_at_ms.min(b.end_at_ms);
            if ov_end > ov_start {
                pairs.push(BriefingConflictPair {
                    first_event_id: a.event_id.clone(),
                    first_title: a.title.clone(),
                    second_event_id: b.event_id.clone(),
                    second_title: b.title.clone(),
                    overlap_mins: (ov_end - ov_start) / MINUTE_MS,
                });
            }
        }
    }
    pairs
}

fn render_unified_markdown(b: &UnifiedTrilogyBriefing) -> String {
    let mut md = String::with_capacity(1536);
    md.push_str(&format!(
        "# 🌐 {} — {} ({})\n",
        b.edition.title(),
        b.civil_date,
        b.workday_label
    ));
    md.push_str(&format!(
        "- **Notification Gate**: `{}` ({})\n",
        b.active_dnd_gate.mode.as_str(),
        b.active_dnd_gate.rationale
    ));
    md.push_str(&format!(
        "- **Focus Capacity**: `{}`m across {} deep-work window(s) | **Inbox Unread**: `{}` | **Tentative Proposals**: `{}`\n",
        b.total_focus_mins,
        b.focus_windows.len(),
        b.hub_unread_total,
        b.tentative_proposals_count
    ));

    if !b.schedule_conflicts.is_empty() || !b.sla_breaches.is_empty() {
        md.push_str("\n## 🚨 Alerts & SLA Escalations\n");
        for c in &b.schedule_conflicts {
            md.push_str(&format!(
                "- ⚠️ **Conflict**: `{}` overlaps `{}` (`{}m`)\n",
                c.first_title, c.second_title, c.overlap_mins
            ));
        }
        for s in &b.sla_breaches {
            md.push_str(&format!("- 🔥 **SLA**: {}\n", s.headline));
        }
    }

    md.push_str("\n## 📅 Schedule (`aumn-cal`)\n");
    if b.today_agenda.is_empty() {
        md.push_str("- No confirmed events scheduled today.\n");
    } else {
        for ev in &b.today_agenda {
            md.push_str(&format!("- `{}` — **{}**\n", ev.local_window, ev.title));
        }
    }
    if let Some(ref tmrw) = b.tomorrow_first_event {
        md.push_str(&format!(
            "- _Tomorrow's First Commitment_: `{}` — **{}**\n",
            tmrw.local_window, tmrw.title
        ));
    }

    if !b.hub_vip_highlights.is_empty() || !b.hub_unread_by_source.is_empty() {
        md.push_str("\n## 📬 Unified Inbox (`aumn-hub`)\n");
        if !b.hub_unread_by_source.is_empty() {
            let breakdown = b
                .hub_unread_by_source
                .iter()
                .map(|(src, cnt)| format!("{src}: {cnt}"))
                .collect::<Vec<_>>()
                .join(", ");
            md.push_str(&format!("- **Backlog by Source**: {breakdown}\n"));
        }
        for vip in &b.hub_vip_highlights {
            md.push_str(&format!(
                "- [#{}, {}] **{}**: {}\n",
                vip.hub_event_id, vip.source, vip.sender, vip.subject_or_snippet
            ));
        }
    }

    if !b.priority_todos.is_empty() || !b.waiting_on_commitments.is_empty() || !b.active_goals.is_empty() {
        md.push_str("\n## 🎯 Goals, Todos & Waiting-On (`aumn-agent` <-> `aumn-cal`)\n");
        for g in &b.active_goals {
            md.push_str(&format!("- 🏆 **{}** (`{}%`)\n", g.title, g.progress_pct));
        }
        for td in &b.priority_todos {
            md.push_str(&format!("- [ ] {td}\n"));
        }
        for wt in &b.waiting_on_commitments {
            md.push_str(&format!("- ⏳ Waiting on: {wt}\n"));
        }
    }
    md
}

fn render_mobile_digest(b: &UnifiedTrilogyBriefing) -> String {
    format!(
        "[{} {}] {} events ({} conflicts), {}m focus, {} hub unread ({} VIP), {} SLA alerts, gate={}",
        b.edition.as_str().to_ascii_uppercase(),
        b.civil_date,
        b.today_agenda.len(),
        b.schedule_conflicts.len(),
        b.total_focus_mins,
        b.hub_unread_total,
        b.hub_vip_highlights.len(),
        b.sla_breaches.len(),
        b.active_dnd_gate.mode.as_str()
    )
}

fn compact_line(s: &str, max_chars: usize) -> String {
    let flat = s.replace(['\r', '\n'], " ");
    let mut out = String::new();
    for (idx, c) in flat.trim().chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}
