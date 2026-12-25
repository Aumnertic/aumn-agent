//! Multi-Turn Thread Context Hydrator, Ellipsis/Pronoun Reference Resolver,
//! Participant Slot-Vote Matrix, and Bilingual Proposal Evidence Formatter.
//!
//! When chat participants negotiate schedules across short conversational turns
//! (e.g., Turn 1: "Architecture review tomorrow 2pm?" -> Turn 2: "2pm conflicts for me, how about 4pm?"
//! -> Turn 3: "4pm works! +1" -> Turn 4: "https://zoom.us/j/998877"), individual messages lack
//! self-contained context. [`ThreadContextSynthesizer`] stitches the thread window, resolves
//! anaphoric shifts ("push back 1 hour", "same time Thursday"), tallies participant consensus,
//! and produces high-signal proposal descriptions for `aumn-cal` and user review cards.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::conflict_analyzer::{ConflictSeverity, ScheduleConflictReport};
use super::dedup_correlator::DraftProposalCluster;
use super::intent_extractor::{CompiledIntentKind, ExtractedHubIntent};
use super::temporal_parser::ParsedTemporalAnchor;
use crate::inbox_client::InboxEvent;
use crate::tools::format_ms_in_tz;

const MINUTE_MS: i64 = 60_000;

/// Disposition expressed by a thread participant toward the latest proposed meeting window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipantSlotStance {
    Proposer,
    Confirmed,
    RequestedShift,
    DeclinedOrCancelled,
    Mentioned,
}

impl ParticipantSlotStance {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proposer => "proposer",
            Self::Confirmed => "confirmed",
            Self::RequestedShift => "requested_shift",
            Self::DeclinedOrCancelled => "declined_or_cancelled",
            Self::Mentioned => "mentioned",
        }
    }
}

/// Per-participant consensus row within a multi-turn scheduling thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticipantConsensusEntry {
    pub participant: String,
    pub stance: ParticipantSlotStance,
    pub last_hub_event_id: i64,
    pub note_excerpt: String,
}

/// Synthesized thread context & consensus summary across a conversation slice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadConversationDigest {
    pub source: String,
    pub conversation_id: String,
    pub canonical_topic: String,
    pub message_count: usize,
    pub earliest_event_id: i64,
    pub latest_event_id: i64,
    pub latest_conference_url: Option<String>,
    pub latest_physical_location: Option<String>,
    pub consensus: Vec<ParticipantConsensusEntry>,
    pub confirmed_participant_count: usize,
    pub has_unanimous_quorum: bool,
}

/// Relative time-delta shift detected in elliptical follow-up turns ("push back 30 mins", "推迟1小时").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelativeShiftDelta {
    pub offset_ms: i64,
    pub duration_override_ms: Option<i64>,
}

/// Stateful/stateless thread context synthesizer enriching extracted intents with prior thread state.
#[derive(Debug, Clone, Default)]
pub struct ThreadContextSynthesizer {
    max_quote_chars: usize,
}

impl ThreadContextSynthesizer {
    pub fn new(max_quote_chars: usize) -> Self {
        Self {
            max_quote_chars: max_quote_chars.clamp(48, 512),
        }
    }

    fn effective_quote_cap(&self) -> usize {
        if self.max_quote_chars == 0 {
            140
        } else {
            self.max_quote_chars
        }
    }

    /// Enrich an [`ExtractedHubIntent`] using an active thread [`DraftProposalCluster`] when the
    /// follow-up message uses relative ellipsis ("push back 1 hour", "推迟半小时", "提前30分钟")
    /// or omits the topic title ("Can we move it to 4pm?").
    pub fn resolve_anaphora_against_cluster(
        &self,
        intent: &mut ExtractedHubIntent,
        raw_body: &str,
        prior_cluster: &DraftProposalCluster,
    ) {
        // 1. Inherit canonical meeting title when follow-up turn is a terse shift/vote.
        if is_generic_followup_title(&intent.synthesized_title) {
            intent.synthesized_title.clone_from(&prior_cluster.title);
        }

        // 2. Carry forward conference URL and physical room unless overridden.
        if intent.conference_url.is_none() {
            intent.conference_url.clone_from(&prior_cluster.conference_url);
        }
        if intent.physical_location.is_none() {
            intent.physical_location.clone_from(&prior_cluster.location);
        }

        // 3. Resolve relative shift ("push back 1 hour" / "推迟1小时" / "提前30分钟") when no absolute
        //    timestamp was parsed by `BilingualTemporalParser`!
        if intent.temporal.is_none()
            && let Some(delta) = parse_relative_shift_delta(raw_body)
        {
            let prev_duration = (prior_cluster.end_at_ms - prior_cluster.start_at_ms).max(15 * MINUTE_MS);
            let new_start = prior_cluster.start_at_ms.saturating_add(delta.offset_ms);
            let new_dur = delta.duration_override_ms.unwrap_or(prev_duration);
            intent.temporal = Some(ParsedTemporalAnchor {
                start_at_ms: new_start,
                end_at_ms: new_start.saturating_add(new_dur),
                all_day: prior_cluster.all_day,
                is_deadline_only: false,
                timezone: prior_cluster.timezone.clone(),
                rrule_hint: None,
                matched_phrase: "relative_thread_shift".to_owned(),
                confidence: 0.88,
            });
            if intent.kind == CompiledIntentKind::InformationalNoise {
                intent.kind = CompiledIntentKind::MeetingReschedule;
                intent.confidence = 0.86;
            }
            intent.evidence_cues.push(format!(
                "anaphoric_shift_{:+}m",
                delta.offset_ms / MINUTE_MS
            ));
        }

        // 4. If follow-up message only changed the clock time on the same day or omitted duration,
        //    preserve the cluster's existing duration if explicit duration wasn't given.
        if let Some(ref mut temp) = intent.temporal
            && !temp.all_day
            && !prior_cluster.all_day
        {
            let prev_dur = prior_cluster.end_at_ms - prior_cluster.start_at_ms;
            if temp.duration_mins() == 45 && prev_dur != 45 * MINUTE_MS && prev_dur > 0 {
                temp.end_at_ms = temp.start_at_ms + prev_dur;
            }
        }
    }

    /// Build a [`ThreadConversationDigest`] over a chronological slice of messages & their extracted intents.
    pub fn summarize_thread(
        &self,
        source: &str,
        conversation_id: &str,
        events_and_intents: &[(&InboxEvent, &ExtractedHubIntent)],
    ) -> ThreadConversationDigest {
        let mut canonical_topic = String::new();
        let mut latest_url = None;
        let mut latest_room = None;
        let mut earliest_id = i64::MAX;
        let mut latest_id = 0i64;
        let mut stances: BTreeMap<String, ParticipantConsensusEntry> = BTreeMap::new();
        let mut mentioned_pool = BTreeSet::new();
        let quote_cap = self.effective_quote_cap();

        for &(ev, intent) in events_and_intents {
            earliest_id = earliest_id.min(ev.id);
            latest_id = latest_id.max(ev.id);

            if canonical_topic.is_empty()
                && !intent.synthesized_title.is_empty()
                && !is_generic_followup_title(&intent.synthesized_title)
            {
                canonical_topic.clone_from(&intent.synthesized_title);
            }
            if let Some(u) = &intent.conference_url {
                latest_url = Some(u.clone());
            }
            if let Some(r) = &intent.physical_location {
                latest_room = Some(r.clone());
            }
            for p in &intent.participants {
                mentioned_pool.insert(p.clone());
            }

            let actor = ev
                .sender_id
                .as_deref()
                .or(ev.sender_name.as_deref())
                .unwrap_or("unknown")
                .trim()
                .to_owned();

            let stance = match intent.kind {
                CompiledIntentKind::MeetingProposal => Some(ParticipantSlotStance::Proposer),
                CompiledIntentKind::MeetingReschedule => {
                    // When someone counter-proposes a new time, prior confirmations reset to Mentioned!
                    for entry in stances.values_mut() {
                        if entry.stance == ParticipantSlotStance::Confirmed {
                            entry.stance = ParticipantSlotStance::Mentioned;
                        }
                    }
                    Some(ParticipantSlotStance::RequestedShift)
                }
                CompiledIntentKind::PeerConfirmationVote => Some(ParticipantSlotStance::Confirmed),
                CompiledIntentKind::MeetingCancellation => {
                    Some(ParticipantSlotStance::DeclinedOrCancelled)
                }
                _ => None,
            };

            if let Some(st) = stance {
                stances.insert(
                    actor.to_lowercase(),
                    ParticipantConsensusEntry {
                        participant: actor,
                        stance: st,
                        last_hub_event_id: ev.id,
                        note_excerpt: compact_single_line(&ev.body, quote_cap),
                    },
                );
            }
        }

        for m in mentioned_pool {
            stances
                .entry(m.to_lowercase())
                .or_insert_with(|| ParticipantConsensusEntry {
                    participant: m,
                    stance: ParticipantSlotStance::Mentioned,
                    last_hub_event_id: latest_id,
                    note_excerpt: String::new(),
                });
        }

        if canonical_topic.is_empty() {
            canonical_topic = format!("Thread {source}:{conversation_id}");
        }

        let consensus: Vec<ParticipantConsensusEntry> = stances.into_values().collect();
        let positive_count = consensus
            .iter()
            .filter(|c| {
                matches!(
                    c.stance,
                    ParticipantSlotStance::Proposer
                        | ParticipantSlotStance::Confirmed
                        | ParticipantSlotStance::RequestedShift
                )
            })
            .count();
        let any_declined = consensus
            .iter()
            .any(|c| c.stance == ParticipantSlotStance::DeclinedOrCancelled);
        let has_unanimous_quorum =
            !consensus.is_empty() && !any_declined && positive_count >= consensus.len().min(2);

        ThreadConversationDigest {
            source: source.to_owned(),
            conversation_id: conversation_id.to_owned(),
            canonical_topic,
            message_count: events_and_intents.len(),
            earliest_event_id: if earliest_id == i64::MAX { 0 } else { earliest_id },
            latest_event_id: latest_id,
            latest_conference_url: latest_url,
            latest_physical_location: latest_room,
            consensus,
            confirmed_participant_count: positive_count,
            has_unanimous_quorum,
        }
    }

    /// Format a rich Markdown summary suitable for `aumn-cal` proposal descriptions and
    /// `AgentWakeupEnvelope` conflict-review notifications.
    pub fn render_proposal_markdown(
        cluster: &DraftProposalCluster,
        conflict: &ScheduleConflictReport,
    ) -> String {
        let mut md = String::with_capacity(512);
        let start_lbl = format_ms_in_tz(cluster.start_at_ms, &cluster.timezone);
        let end_lbl = format_ms_in_tz(cluster.end_at_ms, &cluster.timezone);

        md.push_str(&format!("### 📅 {}\n", cluster.title));
        md.push_str(&format!(
            "- **Window**: `{}` -> `{}` ({})\n",
            start_lbl, end_lbl, cluster.timezone
        ));
        if let Some(loc) = cluster.conference_url.as_deref().or(cluster.location.as_deref()) {
            md.push_str(&format!("- **Location / Join**: {}\n", loc));
        }
        if !cluster.participants.is_empty() {
            md.push_str(&format!(
                "- **Participants**: {}\n",
                cluster.participants.join(", ")
            ));
        }
        md.push_str(&format!(
            "- **Source Provenance**: `{}` ({} correlated message(s): {:?}, confidence `{:.0}%`)\n",
            cluster.source,
            cluster.source_hub_ids.len(),
            cluster.source_hub_ids,
            cluster.confidence * 100.0
        ));

        match conflict.severity {
            ConflictSeverity::Clean => {
                md.push_str("- **Schedule Check**: ✅ Conflict-free on active workday\n");
            }
            sev => {
                md.push_str(&format!(
                    "- **Schedule Check**: ⚠️ `{}` ({} colliding item(s))\n",
                    sev.as_str(),
                    conflict.colliding_events.len()
                ));
                for col in &conflict.colliding_events {
                    md.push_str(&format!(
                        "  - Collides with `{}` ({}, overlap `{}m`)\n",
                        col.title, col.status, col.overlap_mins
                    ));
                }
                if let Some(hw) = &conflict.holiday_warning {
                    md.push_str(&format!("  - Holiday notice: {hw}\n"));
                }
                if !conflict.recommended_alternatives.is_empty() {
                    md.push_str("- **Recommended Free Slots**:\n");
                    for (idx, alt) in conflict.recommended_alternatives.iter().enumerate() {
                        md.push_str(&format!(
                            "  {}. `{}` (score `{:.2}` — {})\n",
                            idx + 1,
                            alt.local_label,
                            alt.score,
                            alt.rationale
                        ));
                    }
                }
            }
        }
        md
    }
}

/// Detect relative shift expressions in English & Chinese ("push back 1 hour", "move 30m earlier",
/// "推迟1小时", "顺延半小时", "提前30分钟").
pub fn parse_relative_shift_delta(text: &str) -> Option<RelativeShiftDelta> {
    let lower = text.to_lowercase();
    let direction: i64 = if [
        "push back", "postpone", "delay", "later", "推迟", "顺延", "延后", "晚一点", "往后推",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        1
    } else if ["move up", "bring forward", "earlier", "提前", "往前调"]
        .iter()
        .any(|k| lower.contains(k))
    {
        -1
    } else {
        return None;
    };

    if text.contains("半小时") || text.contains("半个小时") || lower.contains("half an hour") {
        return Some(RelativeShiftDelta {
            offset_ms: direction * 30 * MINUTE_MS,
            duration_override_ms: None,
        });
    }

    // Scan numeric quantity + unit (`30 mins`, `1.5 hours`, `2小时`, `45分钟`).
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    for win in tokens.windows(2) {
        if let Ok(num) = win[0].parse::<f64>() {
            if win[1].starts_with("hour") || win[1].starts_with("hr") {
                return Some(RelativeShiftDelta {
                    offset_ms: direction * ((num * 60.0) as i64) * MINUTE_MS,
                    duration_override_ms: None,
                });
            }
            if win[1].starts_with("min") {
                return Some(RelativeShiftDelta {
                    offset_ms: direction * (num as i64) * MINUTE_MS,
                    duration_override_ms: None,
                });
            }
        }
    }

    // CJK inline numeric scan (`1小时`, `2个小时`, `45分钟`, `15分`).
    for unit_pair in [("小时", 60_i64), ("分钟", 1_i64)] {
        if let Some(pos) = text.find(unit_pair.0) {
            let prefix = text[..pos].trim_end_matches('个').trim();
            let digits: String = prefix
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if let Ok(val) = digits.parse::<f64>() {
                let mins = (val * unit_pair.1 as f64) as i64;
                if mins > 0 {
                    return Some(RelativeShiftDelta {
                        offset_ms: direction * mins * MINUTE_MS,
                        duration_override_ms: None,
                    });
                }
            }
        }
    }
    None
}

fn is_generic_followup_title(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    if lower.is_empty() || lower.chars().count() <= 6 {
        return true;
    }
    [
        "can we move",
        "can we do",
        "let's move",
        "push back",
        "how about",
        "works for me",
        "sounds good",
        "改期",
        "推迟",
        "可以吗",
        "换成",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn compact_single_line(s: &str, max_chars: usize) -> String {
    let flat = s.replace(['\r', '\n'], " ");
    let mut out = String::new();
    for (i, ch) in flat.trim().chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
