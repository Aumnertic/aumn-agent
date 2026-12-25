//! T-30m Pre-Meeting Executive Dossier Synthesizer (`PreMeetingDossierSynthesizer`).
//!
//! Combines `aumn-cal` event agenda, conference join links, linked `CalGoal` milestones, and
//! open `CalTodo`s WITH `aumn-hub` per-participant interaction history & unanswered threads
//! into a token-budgeted executive briefing and `AgentWakeupEnvelope`.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::participant_graph::{ParticipantContextSummary, ParticipantHistoryResolver};
use crate::cal_client::{CalGoal, CalTodo, CalendarEvent};
use crate::inbox_client::InboxEvent;
use crate::tools::format_ms_in_tz;
use crate::trilogy_federation::inbox_to_cal::{
    DraftProposalCluster, WaitingOnTrackerDraft, bilingual_jaccard_similarity,
};
use crate::trilogy_federation::transport::{
    AgentWakeupEnvelope, CausalTraceContext, WakeupSeverity, WakeupTriggerKind,
};

const MINUTE_MS: i64 = 60_000;

/// Linked goal snapshot surfaced inside a pre-meeting dossier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DossierGoalContext {
    pub goal_id: String,
    pub title: String,
    pub progress_pct: u8,
    pub target_date: Option<String>,
    pub open_milestones: Vec<String>,
}

/// Open action item or waiting-on deliverable relevant to the meeting topic or attendees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DossierRelatedAction {
    pub kind: String, // "todo" | "waiting_on"
    pub id: String,
    pub title: String,
    pub owner_or_list: String,
    pub due_label: Option<String>,
    pub is_overdue: bool,
}

/// Complete synthesized T-30m pre-meeting executive dossier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingExecutiveDossier {
    pub dossier_id: String,
    pub event_id: String,
    pub event_version: i64,
    pub event_title: String,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    pub minutes_until_start: i64,
    pub local_window_label: String,
    pub location_or_join_url: Option<String>,
    pub agenda_notes: String,
    pub participants: Vec<ParticipantContextSummary>,
    pub linked_goals: Vec<DossierGoalContext>,
    pub related_actions: Vec<DossierRelatedAction>,
    pub suggested_talking_points: Vec<String>,
    pub markdown_brief: String,
    pub synthesized_at_ms: i64,
}

impl MeetingExecutiveDossier {
    /// Wrap this dossier into a wire-compatible [`AgentWakeupEnvelope`] for proactive push delivery.
    pub fn to_wakeup_envelope(&self, trace: &CausalTraceContext) -> AgentWakeupEnvelope {
        let severity = if self.minutes_until_start <= 15
            || self.related_actions.iter().any(|a| a.is_overdue)
            || self
                .participants
                .iter()
                .any(|p| p.open_loops.iter().any(|l| l.is_urgent))
        {
            WakeupSeverity::Urgent
        } else {
            WakeupSeverity::Notice
        };

        let mut refs = vec![format!("event:{}", self.event_id)];
        for g in &self.linked_goals {
            refs.push(format!("goal:{}", g.goal_id));
        }
        for act in &self.related_actions {
            refs.push(format!("{}:{}", act.kind, act.id));
        }

        AgentWakeupEnvelope {
            wakeup_id: format!("wk_dos_{}", Uuid::now_v7().simple()),
            dedup_key: format!("pre_meeting_dossier:{}:{}", self.event_id, self.start_at_ms),
            source_service: "aumn-agent".to_owned(),
            trigger_kind: WakeupTriggerKind::PreMeetingDossier,
            severity,
            headline: format!(
                "T-{}m Dossier: {} ({})",
                self.minutes_until_start.max(0),
                self.event_title,
                self.local_window_label
            ),
            markdown_summary: self.markdown_brief.clone(),
            entity_refs: refs,
            payload: serde_json::to_value(self).unwrap_or_default(),
            created_at_ms: self.synthesized_at_ms,
            trace_context: Some(trace.clone()),
        }
    }
}

/// Configuration for [`PreMeetingDossierSynthesizer`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DossierSynthesizerConfig {
    pub lead_window_mins: i64,
    pub max_markdown_chars: usize,
    pub max_talking_points: usize,
    pub topic_match_threshold: f64,
}

impl Default for DossierSynthesizerConfig {
    fn default() -> Self {
        Self {
            lead_window_mins: 30,
            max_markdown_chars: 3_600,
            max_talking_points: 6,
            topic_match_threshold: 0.18,
        }
    }
}

/// Synthesizes T-30m executive dossiers across `aumn-cal`, `aumn-hub`, and `aumn-agent` trackers.
#[derive(Debug, Clone, Default)]
pub struct PreMeetingDossierSynthesizer {
    cfg: DossierSynthesizerConfig,
    participant_resolver: ParticipantHistoryResolver,
}

impl PreMeetingDossierSynthesizer {
    pub fn new(
        cfg: DossierSynthesizerConfig,
        participant_resolver: ParticipantHistoryResolver,
    ) -> Self {
        Self {
            cfg,
            participant_resolver,
        }
    }

    pub fn config(&self) -> &DossierSynthesizerConfig {
        &self.cfg
    }

    pub fn participant_resolver(&self) -> &ParticipantHistoryResolver {
        &self.participant_resolver
    }

    /// Synthesize a complete [`MeetingExecutiveDossier`] for `event`.
    #[allow(clippy::too_many_arguments)]
    pub fn synthesize(
        &self,
        event: &CalendarEvent,
        linked_cluster: Option<&DraftProposalCluster>,
        hub_messages: &[InboxEvent],
        open_todos: &[CalTodo],
        active_goals: &[CalGoal],
        waiting_trackers: &[WaitingOnTrackerDraft],
        now_ms: i64,
    ) -> MeetingExecutiveDossier {
        let identities = self
            .participant_resolver
            .extract_event_participants(event, linked_cluster);
        let participants = self
            .participant_resolver
            .build_participant_summaries(&identities, hub_messages);

        let meeting_corpus = format!("{} {}", event.title, event.description);
        let linked_goals = self.select_relevant_goals(&meeting_corpus, open_todos, event, active_goals);
        let related_actions = self.select_related_actions(
            event,
            &meeting_corpus,
            &participants,
            open_todos,
            waiting_trackers,
            now_ms,
        );
        let suggested_talking_points = self.compile_talking_points(
            event,
            &participants,
            &linked_goals,
            &related_actions,
        );

        let start_lbl = format_ms_in_tz(event.start_at_ms, &event.timezone);
        let end_lbl = format_ms_in_tz(event.end_at_ms, &event.timezone);
        let end_time_only = end_lbl.split_whitespace().last().unwrap_or(&end_lbl);
        let local_window_label = format!("{start_lbl}–{end_time_only}");
        let minutes_until_start = (event.start_at_ms - now_ms) / MINUTE_MS;

        let location_or_join_url = linked_cluster
            .and_then(|c| c.conference_url.clone())
            .or_else(|| event.location.clone());

        let mut dossier = MeetingExecutiveDossier {
            dossier_id: format!("dos_{}_{}", event.id, event.version),
            event_id: event.id.clone(),
            event_version: event.version,
            event_title: event.title.clone(),
            start_at_ms: event.start_at_ms,
            end_at_ms: event.end_at_ms,
            minutes_until_start,
            local_window_label,
            location_or_join_url,
            agenda_notes: event.description.clone(),
            participants,
            linked_goals,
            related_actions,
            suggested_talking_points,
            markdown_brief: String::new(),
            synthesized_at_ms: now_ms,
        };
        dossier.markdown_brief = self.render_markdown(&dossier);
        dossier
    }

    fn select_relevant_goals(
        &self,
        meeting_corpus: &str,
        open_todos: &[CalTodo],
        event: &CalendarEvent,
        goals: &[CalGoal],
    ) -> Vec<DossierGoalContext> {
        let mut explicit_goal_ids: Vec<&str> = open_todos
            .iter()
            .filter(|t| t.scheduled_event_id.as_deref() == Some(event.id.as_str()))
            .filter_map(|t| t.goal_id.as_deref())
            .collect();
        explicit_goal_ids.dedup();

        let mut matched = Vec::new();
        for g in goals {
            let is_explicit = explicit_goal_ids.contains(&g.id.as_str());
            let sim = bilingual_jaccard_similarity(
                meeting_corpus,
                &format!("{} {}", g.title, g.summary),
            );
            if is_explicit || sim >= self.cfg.topic_match_threshold {
                let pct = g.progress_pct.unwrap_or(g.stats.computed_progress_pct);
                let open_ms: Vec<String> = g
                    .milestones
                    .iter()
                    .filter(|m| !m.done)
                    .take(3)
                    .map(|m| match &m.target_date {
                        Some(d) => format!("{} (target {d})", m.title),
                        None => m.title.clone(),
                    })
                    .collect();
                matched.push(DossierGoalContext {
                    goal_id: g.id.clone(),
                    title: g.title.clone(),
                    progress_pct: pct,
                    target_date: g.target_date.clone(),
                    open_milestones: open_ms,
                });
            }
        }
        matched
    }

    fn select_related_actions(
        &self,
        event: &CalendarEvent,
        meeting_corpus: &str,
        participants: &[ParticipantContextSummary],
        open_todos: &[CalTodo],
        waiting_trackers: &[WaitingOnTrackerDraft],
        now_ms: i64,
    ) -> Vec<DossierRelatedAction> {
        let mut actions = Vec::new();

        for td in open_todos.iter().filter(|t| t.status == "todo" || t.status == "tentative") {
            let linked_direct = td.scheduled_event_id.as_deref() == Some(event.id.as_str());
            let topic_match =
                bilingual_jaccard_similarity(meeting_corpus, &format!("{} {}", td.title, td.notes))
                    >= self.cfg.topic_match_threshold;
            let mentions_attendee = participants.iter().any(|p| {
                td.title
                    .to_lowercase()
                    .contains(&p.identity.display_name.to_lowercase())
            });

            if linked_direct || topic_match || mentions_attendee {
                let is_overdue = td.due_at_ms.is_some_and(|at| at < now_ms);
                let due_label = td
                    .due_date
                    .clone()
                    .or_else(|| td.due_at_ms.map(|ms| format_ms_in_tz(ms, &event.timezone)));
                actions.push(DossierRelatedAction {
                    kind: "todo".to_owned(),
                    id: td.id.clone(),
                    title: td.title.clone(),
                    owner_or_list: format!("self ({})", td.list_slug),
                    due_label,
                    is_overdue,
                });
            }
        }

        for wt in waiting_trackers.iter().filter(|w| w.status == "active") {
            let attendee_match = participants.iter().any(|p| {
                p.identity
                    .canonical_key
                    .contains(&wt.counterparty.to_lowercase())
                    || p.identity
                        .display_name
                        .eq_ignore_ascii_case(&wt.counterparty)
            });
            let topic_match = bilingual_jaccard_similarity(meeting_corpus, &wt.title)
                >= self.cfg.topic_match_threshold;

            if attendee_match || topic_match {
                let is_overdue = wt.sla_followup_at_ms < now_ms;
                actions.push(DossierRelatedAction {
                    kind: "waiting_on".to_owned(),
                    id: wt.item_id.clone(),
                    title: wt.title.clone(),
                    owner_or_list: wt.counterparty.clone(),
                    due_label: Some(format_ms_in_tz(wt.sla_followup_at_ms, &event.timezone)),
                    is_overdue,
                });
            }
        }

        actions.sort_by_key(|a| std::cmp::Reverse(a.is_overdue));
        actions.truncate(8);
        actions
    }

    fn compile_talking_points(
        &self,
        event: &CalendarEvent,
        participants: &[ParticipantContextSummary],
        goals: &[DossierGoalContext],
        actions: &[DossierRelatedAction],
    ) -> Vec<String> {
        let mut pts = Vec::new();

        // 1. Overdue waiting-on deliverables from attendees right in the room!
        for act in actions.iter().filter(|a| a.kind == "waiting_on") {
            let tag = if act.is_overdue { "OVERDUE " } else { "" };
            pts.push(format!(
                "Check {tag}deliverable with {}: `{}`",
                act.owner_or_list, act.title
            ));
            if pts.len() >= self.cfg.max_talking_points {
                return pts;
            }
        }

        // 2. Unanswered questions from participants in `aumn-hub`!
        for p in participants {
            for lp in &p.open_loops {
                pts.push(format!(
                    "Address open {} message from {} (#{}): \"{}\"",
                    lp.source, p.identity.display_name, lp.hub_event_id, lp.excerpt
                ));
                if pts.len() >= self.cfg.max_talking_points {
                    return pts;
                }
            }
        }

        // 3. Goal milestones needing alignment.
        for g in goals {
            if let Some(first_ms) = g.open_milestones.first() {
                pts.push(format!(
                    "Align on Goal `{}` ({}% done) — next milestone: {}",
                    g.title, g.progress_pct, first_ms
                ));
                if pts.len() >= self.cfg.max_talking_points {
                    return pts;
                }
            }
        }

        // 4. Fallback agenda bullet extraction from event description.
        for line in event.description.lines().map(str::trim) {
            if (line.starts_with("- ") || line.starts_with("* ")) && pts.len() < self.cfg.max_talking_points {
                pts.push(line[2..].trim().to_owned());
            }
        }

        if pts.is_empty() {
            pts.push(format!("Confirm key decisions and next owners for `{}`", event.title));
        }
        pts
    }

    fn render_markdown(&self, d: &MeetingExecutiveDossier) -> String {
        let mut md = String::with_capacity(1024);
        md.push_str(&format!(
            "## 📋 Pre-Meeting Dossier: {} (T-{}m)\n",
            d.event_title,
            d.minutes_until_start.max(0)
        ));
        md.push_str(&format!("- **Time**: `{}`\n", d.local_window_label));
        if let Some(loc) = &d.location_or_join_url {
            md.push_str(&format!("- **Join / Location**: {loc}\n"));
        }

        if !d.suggested_talking_points.is_empty() {
            md.push_str("\n### 🎯 Suggested Talking Points\n");
            for (i, pt) in d.suggested_talking_points.iter().enumerate() {
                md.push_str(&format!("{}. {}\n", i + 1, pt));
            }
        }

        if !d.participants.is_empty() {
            md.push_str("\n### 👥 Participant Context (`aumn-hub`)\n");
            for p in &d.participants {
                let ch = if p.active_channels.is_empty() {
                    "calendar".to_owned()
                } else {
                    p.active_channels.join(", ")
                };
                md.push_str(&format!(
                    "- **{}** ({} recent msg(s) via `{}`)\n",
                    p.identity.display_name, p.recent_message_count, ch
                ));
                for lp in &p.open_loops {
                    let badge = if lp.is_urgent { "🔥" } else { "❓" };
                    md.push_str(&format!(
                        "  - {badge} [#{}, {}] {}\n",
                        lp.hub_event_id, lp.source, lp.excerpt
                    ));
                }
            }
        }

        if !d.linked_goals.is_empty() {
            md.push_str("\n### 🏆 Linked Goals (`aumn-cal`)\n");
            for g in &d.linked_goals {
                md.push_str(&format!("- **{}** — `{}`% complete\n", g.title, g.progress_pct));
            }
        }

        if !d.related_actions.is_empty() {
            md.push_str("\n### ✅ Open Todos & Waiting-On Commitments\n");
            for a in &d.related_actions {
                let flag = if a.is_overdue { "⚠️ OVERDUE " } else { "" };
                md.push_str(&format!(
                    "- {}[{}] `{}` ({})\n",
                    flag, a.kind, a.title, a.owner_or_list
                ));
            }
        }

        if md.chars().count() > self.cfg.max_markdown_chars {
            let truncated: String = md.chars().take(self.cfg.max_markdown_chars).collect();
            format!("{truncated}\n…")
        } else {
            md
        }
    }
}
