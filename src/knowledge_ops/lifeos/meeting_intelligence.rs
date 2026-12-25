//! Calendar-Aware Pre-Meeting Briefing Pack & Post-Meeting Action-Item Router.
//!
//! Analyzes executive calendar schedules for fragmentation and deep-work erosion,
//! synthesizes structured pre-meeting briefing dossiers joining attendee CRM
//! context with open `CommitmentLedger` items and prior decisions, and parses
//! post-meeting transcripts to route extracted decisions, follow-up calendar holds,
//! Second-Brain PKM notes, and interpersonal commitments automatically.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    deterministic_digest_hex,
    lifeos::{
        commitment_ledger::{
            CommitmentDirection, CommitmentLedger, ConversationUtterance,
            resolve_relative_deadline_secs,
        },
        personal_crm::{ContactContextDossier, InteractionKind, InteractionTouchpoint, PersonalCrmEngine},
    },
};

/// Scheduled calendar meeting event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarMeetingEvent {
    pub meeting_id: String,
    pub title: String,
    pub start_epoch_secs: i64,
    pub end_epoch_secs: i64,
    pub attendee_ids: Vec<String>,
    pub explicit_agenda: Vec<String>,
    pub linked_objective_id: Option<String>,
    pub is_optional: bool,
}

impl CalendarMeetingEvent {
    pub fn duration_minutes(&self) -> i64 {
        ((self.end_epoch_secs - self.start_epoch_secs).max(0)) / 60
    }
}

/// Calendar health audit diagnosing context-switch fragmentation and focus starvation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleHealthReport {
    pub window_total_meetings: usize,
    pub total_meeting_hours: f64,
    pub back_to_back_transitions: usize,
    /// Uninterrupted gaps `>= 90` minutes available during workday windows.
    pub deep_work_blocks_count: usize,
    pub deep_work_total_hours: f64,
    /// Fragmentation score in `[0.0, 1.0]` (`> 0.65` indicates severe calendar thrashing).
    pub fragmentation_index: f64,
    pub optimization_recommendations: Vec<String>,
}

/// Time-boxed agenda segment synthesized for a pre-meeting briefing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgendaTimeboxItem {
    pub allocated_minutes: i64,
    pub topic: String,
    pub owner_hint: String,
}

/// Pre-meeting executive briefing pack generated before a calendar event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreMeetingBriefing {
    pub meeting_id: String,
    pub title: String,
    pub duration_minutes: i64,
    pub attendee_dossiers: Vec<ContactContextDossier>,
    pub mutual_open_commitments: Vec<String>,
    pub suggested_agenda: Vec<AgendaTimeboxItem>,
    pub markdown: String,
}

/// Target downstream subsystem where a post-meeting artifact should be routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionRouteTarget {
    CommitmentLedgerOwedByMe,
    CommitmentLedgerWaitingOn,
    CalendarFollowUpMeeting,
    SecondBrainPermanentNote,
}

/// Routed post-meeting action item with resolved owner, deadline, and destination system.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutedActionItem {
    pub action_id: String,
    pub meeting_id: String,
    pub owner_id: String,
    pub description: String,
    pub due_epoch_secs: Option<i64>,
    pub destination: ActionRouteTarget,
}

/// Structured post-meeting outcome summary extracted from meeting notes or transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostMeetingOutcome {
    pub meeting_id: String,
    pub key_decisions: Vec<String>,
    pub unresolved_parking_lot: Vec<String>,
    pub routed_actions: Vec<RoutedActionItem>,
    pub created_commitment_ids: Vec<String>,
    pub summary_markdown: String,
}

/// Calendar-aware meeting preparation and post-meeting routing engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingIntelligenceEngine {
    pub self_id: String,
}

impl Default for MeetingIntelligenceEngine {
    fn default() -> Self {
        Self {
            self_id: "me".to_string(),
        }
    }
}

impl MeetingIntelligenceEngine {
    pub fn new(self_id: impl Into<String>) -> Self {
        Self {
            self_id: self_id.into(),
        }
    }

    /// Evaluates a slice of calendar meetings over `[workday_start_secs, workday_end_secs]`
    /// for back-to-back fatigue, fragmented micro-gaps (`< 30m`), and deep-work capacity.
    pub fn analyze_schedule_health(
        &self,
        meetings: &[CalendarMeetingEvent],
        workday_start_secs: i64,
        workday_end_secs: i64,
    ) -> ScheduleHealthReport {
        let mut active: Vec<&CalendarMeetingEvent> = meetings
            .iter()
            .filter(|m| m.end_epoch_secs > workday_start_secs && m.start_epoch_secs < workday_end_secs)
            .collect();
        active.sort_by_key(|m| m.start_epoch_secs);

        if active.is_empty() {
            let span_hrs = ((workday_end_secs - workday_start_secs).max(0) as f64) / 3_600.0;
            return ScheduleHealthReport {
                window_total_meetings: 0,
                total_meeting_hours: 0.0,
                back_to_back_transitions: 0,
                deep_work_blocks_count: usize::from(span_hrs >= 1.5),
                deep_work_total_hours: span_hrs,
                fragmentation_index: 0.0,
                optimization_recommendations: Vec::new(),
            };
        }

        let mut total_mtg_secs = 0i64;
        let mut back_to_back = 0usize;
        let mut micro_gaps = 0usize;
        let mut deep_blocks = 0usize;
        let mut deep_secs = 0i64;

        let mut cursor = workday_start_secs;
        for (i, m) in active.iter().enumerate() {
            let s = m.start_epoch_secs.max(workday_start_secs);
            let e = m.end_epoch_secs.min(workday_end_secs);
            if e > s {
                total_mtg_secs += e - s;
            }
            if s > cursor {
                let gap = s - cursor;
                if gap >= 90 * 60 {
                    deep_blocks += 1;
                    deep_secs += gap;
                } else if gap <= 25 * 60 {
                    micro_gaps += 1;
                }
            } else if i > 0 && s - cursor <= 5 * 60 {
                back_to_back += 1;
            }
            cursor = cursor.max(e);
        }

        if workday_end_secs > cursor {
            let tail_gap = workday_end_secs - cursor;
            if tail_gap >= 90 * 60 {
                deep_blocks += 1;
                deep_secs += tail_gap;
            } else if tail_gap <= 25 * 60 {
                micro_gaps += 1;
            }
        }

        let total_window = (workday_end_secs - workday_start_secs).max(3_600) as f64;
        let mtg_ratio = (total_mtg_secs as f64) / total_window;
        let frag = (0.55 * mtg_ratio
            + 0.25 * ((micro_gaps as f64) / (active.len() as f64))
            + 0.20 * ((back_to_back as f64) / (active.len() as f64)))
            .clamp(0.0, 1.0);

        let mut recs = Vec::new();
        if back_to_back >= 2 {
            recs.push(format!(
                "Shorten {} back-to-back meetings by 5-10 minutes to prevent context-switch spillover.",
                back_to_back
            ));
        }
        if deep_blocks == 0 {
            recs.push(
                "Zero >=90m deep-work blocks remain: batch isolated 30m syncs or decline optional meetings."
                    .to_string(),
            );
        }
        let optional_cnt = active.iter().filter(|m| m.is_optional).count();
        if mtg_ratio > 0.65 && optional_cnt > 0 {
            recs.push(format!(
                "Meeting load exceeds 65% of window: request async notes for {} optional meeting(s).",
                optional_cnt
            ));
        }

        ScheduleHealthReport {
            window_total_meetings: active.len(),
            total_meeting_hours: (total_mtg_secs as f64) / 3_600.0,
            back_to_back_transitions: back_to_back,
            deep_work_blocks_count: deep_blocks,
            deep_work_total_hours: (deep_secs as f64) / 3_600.0,
            fragmentation_index: frag,
            optimization_recommendations: recs,
        }
    }

    /// Synthesizes a 1-page pre-meeting briefing pack combining attendee CRM dossiers and open commitments.
    pub fn prepare_pre_meeting_brief(
        &self,
        meeting: &CalendarMeetingEvent,
        crm: &PersonalCrmEngine,
        ledger: &CommitmentLedger,
        now_epoch_secs: i64,
    ) -> PreMeetingBriefing {
        let mut dossiers = Vec::new();
        let mut mutual_commitments = Vec::new();

        for attendee in &meeting.attendee_ids {
            if attendee.eq_ignore_ascii_case(&self.self_id) {
                continue;
            }
            if let Some(dossier) = crm.build_context_dossier(attendee, ledger, now_epoch_secs) {
                for owed in &dossier.owed_by_me_items {
                    mutual_commitments.push(format!("Owed to {}: {}", dossier.contact.full_name, owed));
                }
                for wait in &dossier.waiting_on_items {
                    mutual_commitments.push(format!(
                        "Waiting on {}: {}",
                        dossier.contact.full_name, wait
                    ));
                }
                dossiers.push(dossier);
            }
        }

        let duration = meeting.duration_minutes().max(15);
        let suggested_agenda = build_timeboxed_agenda(duration, &meeting.explicit_agenda, &mutual_commitments);
        let markdown = render_pre_meeting_markdown(meeting, duration, &dossiers, &mutual_commitments, &suggested_agenda);

        PreMeetingBriefing {
            meeting_id: meeting.meeting_id.clone(),
            title: meeting.title.clone(),
            duration_minutes: duration,
            attendee_dossiers: dossiers,
            mutual_open_commitments: mutual_commitments,
            suggested_agenda,
            markdown,
        }
    }

    /// Parses a post-meeting transcript or notes block, logs CRM interactions for all attendees,
    /// extracts decisions & open questions, and routes action items into `CommitmentLedger`,
    /// calendar follow-up holds, and Second-Brain permanent note seeds.
    pub fn process_post_meeting_transcript(
        &self,
        meeting: &CalendarMeetingEvent,
        transcript: &str,
        crm: &mut PersonalCrmEngine,
        ledger: &mut CommitmentLedger,
    ) -> PostMeetingOutcome {
        let mut decisions = Vec::new();
        let mut parking_lot = Vec::new();
        let mut routed_actions = Vec::new();
        let mut created_commitment_ids = Vec::new();
        let mut discovered_topics = BTreeSet::new();

        for word in transcript.split_whitespace() {
            if let Some(tag) = word.strip_prefix('#') {
                let clean = tag.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '/');
                if clean.len() >= 3 {
                    discovered_topics.insert(clean.to_lowercase());
                }
            }
        }

        for (line_idx, raw_line) in transcript.lines().enumerate() {
            let trimmed = raw_line.trim().trim_start_matches(['-', '*', ' ']).trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_lowercase();

            // 1. Decision extraction
            if let Some(dec) = strip_case_insensitive_prefix(trimmed, "decision:")
                .or_else(|| strip_case_insensitive_prefix(trimmed, "decided:"))
                .or_else(|| strip_case_insensitive_prefix(trimmed, "agreed:"))
            {
                decisions.push(dec.trim().to_string());
                continue;
            }

            // 2. Open question / parking lot extraction
            if strip_case_insensitive_prefix(trimmed, "open question:").is_some()
                || strip_case_insensitive_prefix(trimmed, "parking lot:").is_some()
                || (trimmed.ends_with('?') && lower.contains("how should we"))
            {
                parking_lot.push(trimmed.to_string());
                continue;
            }

            // 3. Explicit knowledge capture routing (`NOTE:` / `INSIGHT:` / `ZETTEL:`)
            if let Some(note_body) = strip_case_insensitive_prefix(trimmed, "note:")
                .or_else(|| strip_case_insensitive_prefix(trimmed, "insight:"))
            {
                routed_actions.push(RoutedActionItem {
                    action_id: format!(
                        "act-{}",
                        deterministic_digest_hex(&format!("{}:{line_idx}", meeting.meeting_id), 8)
                    ),
                    meeting_id: meeting.meeting_id.clone(),
                    owner_id: self.self_id.clone(),
                    description: note_body.trim().to_string(),
                    due_epoch_secs: None,
                    destination: ActionRouteTarget::SecondBrainPermanentNote,
                });
                continue;
            }

            // 4. Calendar follow-up scheduling (`FOLLOWUP:` / `"schedule a follow-up"`)
            if lower.contains("schedule a follow-up")
                || lower.contains("schedule follow-up")
                || strip_case_insensitive_prefix(trimmed, "followup:").is_some()
            {
                let due = resolve_relative_deadline_secs(trimmed, meeting.end_epoch_secs);
                routed_actions.push(RoutedActionItem {
                    action_id: format!(
                        "act-{}",
                        deterministic_digest_hex(&format!("{}:cal:{line_idx}", meeting.meeting_id), 8)
                    ),
                    meeting_id: meeting.meeting_id.clone(),
                    owner_id: self.self_id.clone(),
                    description: trimmed.to_string(),
                    due_epoch_secs: due,
                    destination: ActionRouteTarget::CalendarFollowUpMeeting,
                });
                continue;
            }

            // 5. Speaker-attributed or `@owner` action lines -> route into CommitmentLedger!
            let (speaker, body) = parse_speaker_turn(trimmed, &self.self_id);
            let counterparty = meeting
                .attendee_ids
                .iter()
                .find(|a| !a.eq_ignore_ascii_case(&speaker))
                .cloned();

            let utterance = ConversationUtterance {
                message_id: format!("{}-L{line_idx}", meeting.meeting_id),
                channel: "meeting_transcript".to_string(),
                speaker_id: speaker,
                counterparty_id: counterparty,
                timestamp_epoch_secs: meeting.end_epoch_secs,
                text: body.to_string(),
                linked_objective_id: meeting.linked_objective_id.clone(),
            };

            let cids = ledger.ingest_utterance(&utterance);
            for cid in cids {
                if let Some(rec) = ledger.get(&cid) {
                    let dest = match rec.direction {
                        CommitmentDirection::OwedByMe => ActionRouteTarget::CommitmentLedgerOwedByMe,
                        CommitmentDirection::WaitingOn => ActionRouteTarget::CommitmentLedgerWaitingOn,
                    };
                    routed_actions.push(RoutedActionItem {
                        action_id: format!("act-{cid}"),
                        meeting_id: meeting.meeting_id.clone(),
                        owner_id: if rec.direction == CommitmentDirection::OwedByMe {
                            self.self_id.clone()
                        } else {
                            rec.counterparty_id.clone()
                        },
                        description: rec.description.clone(),
                        due_epoch_secs: rec.due_epoch_secs,
                        destination: dest,
                    });
                }
                created_commitment_ids.push(cid);
            }
        }

        // Log CRM touchpoint automatically for every non-self attendee
        let kind = if meeting.attendee_ids.len() <= 2 {
            InteractionKind::OneOnOneMeeting
        } else {
            InteractionKind::GroupMeeting
        };
        let topics_vec: Vec<String> = if discovered_topics.is_empty() {
            vec![meeting.title.clone()]
        } else {
            discovered_topics.into_iter().collect()
        };

        for attendee in &meeting.attendee_ids {
            if attendee.eq_ignore_ascii_case(&self.self_id) {
                continue;
            }
            crm.log_interaction(InteractionTouchpoint {
                interaction_id: format!("mtg-{}-{attendee}", meeting.meeting_id),
                contact_id: attendee.clone(),
                timestamp_epoch_secs: meeting.end_epoch_secs,
                kind,
                initiated_by_self: true,
                summary: format!(
                    "Met in `{}` ({} decisions, {} actions)",
                    meeting.title,
                    decisions.len(),
                    routed_actions.len()
                ),
                topics: topics_vec.clone(),
            });
        }

        let summary_markdown =
            render_post_meeting_markdown(meeting, &decisions, &routed_actions, &parking_lot);

        PostMeetingOutcome {
            meeting_id: meeting.meeting_id.clone(),
            key_decisions: decisions,
            unresolved_parking_lot: parking_lot,
            routed_actions,
            created_commitment_ids,
            summary_markdown,
        }
    }
}

fn build_timeboxed_agenda(
    duration_mins: i64,
    explicit_agenda: &[String],
    mutual_commitments: &[String],
) -> Vec<AgendaTimeboxItem> {
    let mut items = Vec::new();
    let wrap_mins = (duration_mins / 6).clamp(3, 10);
    let mut remaining = (duration_mins - wrap_mins).max(5);

    if !mutual_commitments.is_empty() {
        let sync_mins = (duration_mins / 5).clamp(5, 12).min(remaining);
        items.push(AgendaTimeboxItem {
            allocated_minutes: sync_mins,
            topic: format!(
                "Review {} open commitment(s) & unblockers",
                mutual_commitments.len()
            ),
            owner_hint: "All".to_string(),
        });
        remaining = (remaining - sync_mins).max(0);
    }

    if explicit_agenda.is_empty() {
        if remaining > 0 {
            items.push(AgendaTimeboxItem {
                allocated_minutes: remaining,
                topic: "Core strategic discussion & decision alignment".to_string(),
                owner_hint: "Lead".to_string(),
            });
        }
    } else {
        let per_topic = (remaining / (explicit_agenda.len() as i64)).max(5);
        for topic in explicit_agenda {
            items.push(AgendaTimeboxItem {
                allocated_minutes: per_topic,
                topic: topic.clone(),
                owner_hint: "All".to_string(),
            });
        }
    }

    items.push(AgendaTimeboxItem {
        allocated_minutes: wrap_mins,
        topic: "Confirm decisions, owners, and explicit deadlines".to_string(),
        owner_hint: "Chair".to_string(),
    });
    items
}

fn strip_case_insensitive_prefix<'a>(s: &'a str, prefix_lower: &str) -> Option<&'a str> {
    if s.len() >= prefix_lower.len() && s[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower) {
        Some(&s[prefix_lower.len()..])
    } else {
        None
    }
}

fn parse_speaker_turn<'a>(line: &'a str, default_self: &str) -> (String, &'a str) {
    if let Some((lhs, rhs)) = line.split_once(':') {
        let clean = lhs.trim();
        if !clean.is_empty()
            && clean.split_whitespace().count() == 1
            && clean
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        {
            return (clean.to_lowercase(), rhs.trim());
        }
    }
    (default_self.to_string(), line)
}

fn render_pre_meeting_markdown(
    meeting: &CalendarMeetingEvent,
    duration: i64,
    dossiers: &[ContactContextDossier],
    commitments: &[String],
    agenda: &[AgendaTimeboxItem],
) -> String {
    let mut md = String::with_capacity(1536);
    let _ = writeln!(md, "# Pre-Meeting Brief: {} ({duration}m)", meeting.title);
    let _ = writeln!(md);
    if !dossiers.is_empty() {
        let _ = writeln!(md, "## Attendee Context");
        for d in dossiers {
            let _ = writeln!(
                md,
                "- **{}** ({:?}, warmth {:.2}, reliability {:.0}%)",
                d.contact.full_name,
                d.contact.tier,
                d.warmth_score,
                d.reliability.reliability_index * 100.0
            );
            for tp in d.talking_points.iter().take(2) {
                let _ = writeln!(md, "  - {tp}");
            }
        }
        let _ = writeln!(md);
    }
    if !commitments.is_empty() {
        let _ = writeln!(md, "## Mutual Open Commitments");
        for c in commitments {
            let _ = writeln!(md, "- {c}");
        }
        let _ = writeln!(md);
    }
    let _ = writeln!(md, "## Suggested Time-Boxed Agenda");
    for a in agenda {
        let _ = writeln!(
            md,
            "- **{}m** — {} *({})*",
            a.allocated_minutes, a.topic, a.owner_hint
        );
    }
    md
}

fn render_post_meeting_markdown(
    meeting: &CalendarMeetingEvent,
    decisions: &[String],
    actions: &[RoutedActionItem],
    parking: &[String],
) -> String {
    let mut md = String::with_capacity(1024);
    let _ = writeln!(md, "# Post-Meeting Summary: {}", meeting.title);
    let _ = writeln!(md);
    if !decisions.is_empty() {
        let _ = writeln!(md, "## Decisions Locked");
        for d in decisions {
            let _ = writeln!(md, "- {d}");
        }
        let _ = writeln!(md);
    }
    if !actions.is_empty() {
        let _ = writeln!(md, "## Routed Action Items");
        for a in actions {
            let _ = writeln!(
                md,
                "- [{:?}] **@{}**: {}",
                a.destination, a.owner_id, a.description
            );
        }
        let _ = writeln!(md);
    }
    if !parking.is_empty() {
        let _ = writeln!(md, "## Parking Lot");
        for p in parking {
            let _ = writeln!(md, "- {p}");
        }
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::lifeos::personal_crm::{ContactProfile, RelationshipTier};

    #[test]
    fn prepares_brief_audits_fragmentation_and_routes_post_meeting_actions() {
        let mut crm = PersonalCrmEngine::new();
        crm.upsert_contact(ContactProfile {
            contact_id: "marcus".into(),
            full_name: "Marcus Vance".into(),
            organization: Some("CoreInfra".into()),
            role_title: Some("VP Eng".into()),
            timezone_iana: None,
            tier: RelationshipTier::InnerCircle,
            custom_cadence_days: None,
            strategic_tags: BTreeSet::new(),
            personal_context_notes: vec!["Leading Q1 latency initiative".into()],
        });

        let mut ledger = CommitmentLedger::default();
        let engine = MeetingIntelligenceEngine::default();
        let t0 = 1_766_750_000;

        let mtg = CalendarMeetingEvent {
            meeting_id: "mtg-q1-arch".into(),
            title: "Q1 Architecture Sync".into(),
            start_epoch_secs: t0,
            end_epoch_secs: t0 + 1_800,
            attendee_ids: vec!["me".into(), "marcus".into()],
            explicit_agenda: vec!["Finalize regional failover SLO".into()],
            linked_objective_id: Some("obj-rel".into()),
            is_optional: false,
        };

        let brief = engine.prepare_pre_meeting_brief(&mtg, &crm, &ledger, t0 - 600);
        assert_eq!(brief.attendee_dossiers.len(), 1);
        assert!(!brief.suggested_agenda.is_empty());

        let transcript = r#"
DECISION: Adopt active-active regional read replicas for tier-0 endpoints #architecture
marcus: I will share the failover chaos-test schedule tomorrow.
me: I'll send the revised error-budget policy by EOD.
INSIGHT: Quorum read leases eliminate cross-region RTT on 92% of lookups.
FOLLOWUP: Schedule a follow-up architecture dry-run next week.
"#;

        let outcome = engine.process_post_meeting_transcript(&mtg, transcript, &mut crm, &mut ledger);
        assert_eq!(outcome.key_decisions.len(), 1);
        assert_eq!(outcome.created_commitment_ids.len(), 2);
        assert_eq!(outcome.routed_actions.len(), 4);
        assert_eq!(crm.interactions_for("marcus").len(), 1);
    }
}
