//! Autonomous Inbound Message Intent Classifier, Video-Conference URL Extractor,
//! Participant Handle Harvester, and Action/Waiting-On Commitment Detector for `aumn-hub` events.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::OnceLock;

use super::temporal_parser::{BilingualTemporalParser, InlineIcsInvite, ParsedTemporalAnchor};
use crate::inbox_client::InboxEvent;

/// High-level scheduling or task intent classified from an inbound `aumn-hub` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompiledIntentKind {
    /// New meeting proposal, sync request, or `.ics` `REQUEST` invitation.
    MeetingProposal,
    /// Modification / time-shift of an existing or active thread draft meeting ("move to 4pm", "改期").
    MeetingReschedule,
    /// Cancellation of a proposed or scheduled meeting ("cancel today's sync", "会议取消", `.ics` `CANCEL`).
    MeetingCancellation,
    /// Peer confirmation / "+1 works for me" reinforcing an active draft proposal in the same thread.
    PeerConfirmationVote,
    /// Self-owned action item or deliverable with a target deadline ("please review by Friday", "周五前提交").
    ActionDeadlineTodo,
    /// External / third-party promise or waiting-on dependency ("Bob will send the draft tomorrow").
    WaitingOnCommitment,
    /// Routine chatter, newsletter, automated notification, or non-actionable noise.
    InformationalNoise,
}

impl CompiledIntentKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MeetingProposal => "meeting_proposal",
            Self::MeetingReschedule => "meeting_reschedule",
            Self::MeetingCancellation => "meeting_cancellation",
            Self::PeerConfirmationVote => "peer_confirmation_vote",
            Self::ActionDeadlineTodo => "action_deadline_todo",
            Self::WaitingOnCommitment => "waiting_on_commitment",
            Self::InformationalNoise => "informational_noise",
        }
    }

    pub const fn is_actionable(self) -> bool {
        !matches!(self, Self::InformationalNoise)
    }
}

/// Extracted structured intent produced from a single `InboxEvent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedHubIntent {
    pub hub_event_id: i64,
    pub source: String,
    pub conversation_id: Option<String>,
    pub sender_display: String,
    pub kind: CompiledIntentKind,
    pub synthesized_title: String,
    pub summary_notes: String,
    pub temporal: Option<ParsedTemporalAnchor>,
    pub ics_invite: Option<InlineIcsInvite>,
    pub conference_url: Option<String>,
    pub physical_location: Option<String>,
    pub participants: Vec<String>,
    pub counterparty_owner: Option<String>,
    pub category: String,
    /// Priority `1` (P0 urgent) .. `4` (low), aligned with `aumn-cal` `priority` scale (`1..=4`, default `2`).
    pub priority: i64,
    pub confidence: f64,
    pub evidence_cues: Vec<String>,
}

struct IntentRegexes {
    conf_url: Regex,
    room_en: Regex,
    room_cjk: Regex,
    mention_or_email: Regex,
    waiting_en: Regex,
    waiting_cjk: Regex,
}

fn intent_regexes() -> &'static IntentRegexes {
    static RE: OnceLock<IntentRegexes> = OnceLock::new();
    RE.get_or_init(|| IntentRegexes {
        conf_url: Regex::new(
            r"https://(?:[a-zA-Z0-9.-]+\.)?(?:zoom\.us/j/[^\s>]+|meet\.google\.com/[a-z]{3}-[a-z]{4}-[a-z]{3}[^\s>]*|teams\.microsoft\.com/l/meetup-join/[^\s>]+|vc\.feishu\.cn/j/[^\s>]+|meeting\.tencent\.com/dm/[^\s>]+|webex\.com/meet/[^\s>]+)",
        )
        .expect("conference url regex"),
        room_en: Regex::new(r"(?i)\b(?:room|conf(?:erence)?\s*room|bldg|building)\s+[A-Z0-9][A-Za-z0-9._-]{0,20}\b")
            .expect("room en regex"),
        room_cjk: Regex::new(r"(?:\d+[层楼F]\s*)?[\p{Han}A-Za-z0-9]{1,12}(?:会议室|洽谈室)").expect("room cjk regex"),
        mention_or_email: Regex::new(r"(?:@[A-Za-z0-9_.-]{2,32}|[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,10})")
            .expect("mention/email regex"),
        waiting_en: Regex::new(
            r"(?i)\b([A-Z][a-z]+|@[A-Za-z0-9_.-]+)\s+(?:will\s+send|promised\s+to|owes\s+us|is\s+going\s+to\s+share|to\s+get\s+back)\b",
        )
        .expect("waiting en regex"),
        waiting_cjk: Regex::new(r"(?:等待?|让|由)\s*(@?[\p{Han}A-Za-z0-9_-]{2,16})\s*(?:回复|反馈|提供|发来|确认|跟进)")
            .expect("waiting cjk regex"),
    })
}

/// Configurable rule + lexical + structural intent extractor for `aumn-hub` messages.
#[derive(Debug, Clone)]
pub struct HubIntentExtractor {
    temporal_parser: BilingualTemporalParser,
    self_aliases: BTreeSet<String>,
}

impl Default for HubIntentExtractor {
    fn default() -> Self {
        Self::new(BilingualTemporalParser::default())
    }
}

impl HubIntentExtractor {
    pub fn new(temporal_parser: BilingualTemporalParser) -> Self {
        Self {
            temporal_parser,
            self_aliases: BTreeSet::new(),
        }
    }

    pub fn with_self_aliases<I, S>(mut self, aliases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.self_aliases = aliases
            .into_iter()
            .map(|s| s.into().trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        self
    }

    pub fn temporal_parser(&self) -> &BilingualTemporalParser {
        &self.temporal_parser
    }

    /// Analyze an `InboxEvent` and extract its structured Trilogy intent, temporal anchor,
    /// meeting coordinates, participants, and confidence score.
    pub fn extract(&self, event: &InboxEvent) -> ExtractedHubIntent {
        let anchor_ref_ms = event.occurred_at_ms.unwrap_or(event.received_at_ms);
        let sender_display = event
            .sender_name
            .as_deref()
            .or(event.sender_id.as_deref())
            .unwrap_or("unknown")
            .to_owned();

        let combined_text = match event.title.as_deref().filter(|t| !t.trim().is_empty()) {
            Some(title) => format!("{title}\n{}", event.body),
            None => event.body.clone(),
        };

        let re = intent_regexes();
        let conference_url = re.conf_url.find(&combined_text).map(|m| m.as_str().to_owned());
        let physical_location = re
            .room_cjk
            .find(&combined_text)
            .or_else(|| re.room_en.find(&combined_text))
            .map(|m| m.as_str().trim().to_owned());

        let mut participants = BTreeSet::new();
        if let Some(sid) = event.sender_id.as_deref().filter(|s| !s.trim().is_empty()) {
            participants.insert(sid.trim().to_owned());
        }
        for m in re.mention_or_email.find_iter(&combined_text) {
            let handle = m.as_str().trim_start_matches('@').to_owned();
            if !self.self_aliases.contains(&handle.to_lowercase()) {
                participants.insert(handle);
            }
        }

        // 1. Check for inline RFC 5545 `.ics` invitation or cancellation first!
        if let Ok(Some(ics)) = self.temporal_parser.parse_inline_ics(&combined_text) {
            for att in &ics.attendees {
                participants.insert(att.clone());
            }
            if let Some(org) = &ics.organizer {
                participants.insert(org.clone());
            }
            let is_cancel = ics.method.as_deref() == Some("CANCEL")
                || ics.status.as_deref() == Some("CANCELLED");
            let kind = if is_cancel {
                CompiledIntentKind::MeetingCancellation
            } else {
                CompiledIntentKind::MeetingProposal
            };
            let loc = ics
                .location
                .clone()
                .or_else(|| conference_url.clone())
                .or_else(|| physical_location.clone());
            return ExtractedHubIntent {
                hub_event_id: event.id,
                source: event.source.clone(),
                conversation_id: event.conversation_id.clone(),
                sender_display,
                kind,
                synthesized_title: ics.summary.clone(),
                summary_notes: build_citation_notes(event, ics.description.as_deref()),
                temporal: Some(ics.temporal.clone()),
                ics_invite: Some(ics),
                conference_url,
                physical_location: loc,
                participants: participants.into_iter().collect(),
                counterparty_owner: None,
                category: "meeting".to_owned(),
                priority: infer_priority(event, &combined_text),
                confidence: 0.99,
                evidence_cues: vec!["inline_ics_vevent".to_owned()],
            };
        }

        // 2. Filter obvious automated bulk newsletters / noreply / muted noise early.
        if is_automated_newsletter_or_noise(event, &combined_text) {
            return self.noise_intent(event, sender_display, participants);
        }

        let temporal = self.temporal_parser.parse_natural(&combined_text, anchor_ref_ms);
        let lower = combined_text.to_lowercase();
        let mut cues = Vec::new();

        let has_cancel_cue = match_any_cue(
            &lower,
            &[
                "cancel our", "cancel the meeting", "cancel today", "called off", "won't make it, let's cancel",
                "取消会议", "例会取消", "今天取消", "会议取消", "先取消",
            ],
            &mut cues,
        );
        let has_reschedule_cue = match_any_cue(
            &lower,
            &[
                "reschedule", "move our", "move the meeting", "push back", "shift to", "instead of",
                "can we do", "make it", "改期", "改到", "推迟到", "顺延到", "调到", "换成",
            ],
            &mut cues,
        );
        let has_meeting_cue = conference_url.is_some()
            || physical_location.is_some()
            || match_any_cue(
                &lower,
                &[
                    "let's sync", "lets sync", "quick sync", "1:1", "one-on-one", "standup", "kickoff",
                    "hop on a call", "schedule a", "catch up", "meeting", "review session", "coffee chat",
                    "开个会", "对齐一下", "碰一下", "同步一下", "约个时间", "电话会", "视频会", "评审会", "讨论一下",
                ],
                &mut cues,
            );
        let has_confirm_vote = match_any_cue(
            &lower,
            &[
                "+1", "works for me", "sounds good", "see you then", "locked in", "that time works",
                "可以的", "没问题", "到时候见", "收到，准时参加", "这个时间可以",
            ],
            &mut cues,
        );
        let has_todo_cue = match_any_cue(
            &lower,
            &[
                "please review", "please send", "please submit", "action item", "todo:", "need you to",
                "don't forget to", "remember to", "deliverable", "请提交", "请审核", "麻烦发一下",
                "记得完成", "待办", "需要你", "请确认",
            ],
            &mut cues,
        );

        let waiting_counterparty = extract_waiting_counterparty(&combined_text, &lower, re, &mut cues);

        // Priority decision tree over extracted signals:
        let (kind, confidence) = if has_cancel_cue {
            (CompiledIntentKind::MeetingCancellation, 0.89)
        } else if has_reschedule_cue && temporal.is_some() {
            (
                CompiledIntentKind::MeetingReschedule,
                (0.84 + temporal.as_ref().map_or(0.0, |t| t.confidence * 0.1)).min(0.95),
            )
        } else if let Some(ref owner) = waiting_counterparty {
            let _ = owner;
            (
                CompiledIntentKind::WaitingOnCommitment,
                if temporal.is_some() { 0.88 } else { 0.79 },
            )
        } else if has_todo_cue && (temporal.is_some() || lower.contains("asap") || combined_text.contains("尽快")) {
            let is_pure_deadline = temporal.as_ref().is_none_or(|t| t.is_deadline_only);
            if is_pure_deadline && !has_meeting_cue {
                (CompiledIntentKind::ActionDeadlineTodo, 0.87)
            } else if has_meeting_cue && temporal.is_some() {
                (CompiledIntentKind::MeetingProposal, 0.86)
            } else {
                (CompiledIntentKind::ActionDeadlineTodo, 0.83)
            }
        } else if has_meeting_cue && temporal.is_some() {
            let base: f64 = if conference_url.is_some() { 0.92 } else { 0.85 };
            (CompiledIntentKind::MeetingProposal, base)
        } else if conference_url.is_some() {
            // Standalone Zoom/Meet link dropped into an active meeting negotiation thread!
            cues.push("standalone_conference_url".to_owned());
            (CompiledIntentKind::MeetingReschedule, 0.82)
        } else if has_confirm_vote && combined_text.chars().count() <= 120 {
            (CompiledIntentKind::PeerConfirmationVote, 0.80)
        } else if let Some(ref t) = temporal
            && t.is_deadline_only
        {
            (CompiledIntentKind::ActionDeadlineTodo, 0.78)
        } else {
            return self.noise_intent(event, sender_display, participants);
        };

        let synthesized_title = synthesize_clean_title(event, kind, &sender_display, waiting_counterparty.as_deref());
        let category = match kind {
            CompiledIntentKind::MeetingProposal
            | CompiledIntentKind::MeetingReschedule
            | CompiledIntentKind::MeetingCancellation
            | CompiledIntentKind::PeerConfirmationVote => "meeting".to_owned(),
            CompiledIntentKind::ActionDeadlineTodo => "work".to_owned(),
            CompiledIntentKind::WaitingOnCommitment => "followup".to_owned(),
            CompiledIntentKind::InformationalNoise => "general".to_owned(),
        };

        ExtractedHubIntent {
            hub_event_id: event.id,
            source: event.source.clone(),
            conversation_id: event.conversation_id.clone(),
            sender_display,
            kind,
            synthesized_title,
            summary_notes: build_citation_notes(event, None),
            temporal,
            ics_invite: None,
            conference_url,
            physical_location,
            participants: participants.into_iter().collect(),
            counterparty_owner: waiting_counterparty,
            category,
            priority: infer_priority(event, &combined_text),
            confidence,
            evidence_cues: cues,
        }
    }

    fn noise_intent(
        &self,
        event: &InboxEvent,
        sender_display: String,
        participants: BTreeSet<String>,
    ) -> ExtractedHubIntent {
        ExtractedHubIntent {
            hub_event_id: event.id,
            source: event.source.clone(),
            conversation_id: event.conversation_id.clone(),
            sender_display,
            kind: CompiledIntentKind::InformationalNoise,
            synthesized_title: String::new(),
            summary_notes: String::new(),
            temporal: None,
            ics_invite: None,
            conference_url: None,
            physical_location: None,
            participants: participants.into_iter().collect(),
            counterparty_owner: None,
            category: "general".to_owned(),
            priority: 3,
            confidence: 0.10,
            evidence_cues: Vec::new(),
        }
    }
}

fn match_any_cue(lower_text: &str, patterns: &[&str], out: &mut Vec<String>) -> bool {
    let mut hit = false;
    for &pat in patterns {
        if lower_text.contains(pat) {
            out.push(pat.to_owned());
            hit = true;
            break;
        }
    }
    hit
}

fn extract_waiting_counterparty(
    raw_text: &str,
    lower_text: &str,
    re: &IntentRegexes,
    cues: &mut Vec<String>,
) -> Option<String> {
    if let Some(cap) = re.waiting_cjk.captures(raw_text) {
        cues.push("cjk_waiting_on".to_owned());
        return Some(cap[1].trim_start_matches('@').to_owned());
    }
    if let Some(cap) = re.waiting_en.captures(raw_text) {
        let candidate = cap[1].trim_start_matches('@');
        if !matches!(candidate.to_ascii_lowercase().as_str(), "i" | "we" | "you") {
            cues.push("en_waiting_on".to_owned());
            return Some(candidate.to_owned());
        }
    }
    if lower_text.contains("waiting on ") || lower_text.contains("blocked on ") {
        cues.push("waiting_on_phrase".to_owned());
        let after = lower_text
            .split_once("waiting on ")
            .or_else(|| lower_text.split_once("blocked on "))
            .map(|(_, r)| r)?;
        let token = after.split_whitespace().next()?.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if !token.is_empty() {
            return Some(token.to_owned());
        }
    }
    None
}

fn is_automated_newsletter_or_noise(event: &InboxEvent, text: &str) -> bool {
    if event.policy.as_deref() == Some("mute") {
        return true;
    }
    let sender_l = event.sender_id.as_deref().unwrap_or_default().to_ascii_lowercase();
    let lower = text.to_lowercase();
    if (sender_l.contains("noreply") || sender_l.contains("no-reply") || sender_l.contains("newsletter"))
        && (lower.contains("unsubscribe") || lower.contains("view in browser"))
    {
        return true;
    }
    false
}

fn infer_priority(event: &InboxEvent, text: &str) -> i64 {
    if event.policy.as_deref() == Some("priority") {
        return 1;
    }
    let lower = text.to_lowercase();
    if ["urgent", "p0", "asap", "critical", "blocker", "紧急", "火急", "马上"]
        .iter()
        .any(|k| lower.contains(k))
    {
        1
    } else if ["important", "p1", "priority", "重要", "优先"].iter().any(|k| lower.contains(k)) {
        2
    } else {
        2
    }
}

fn synthesize_clean_title(
    event: &InboxEvent,
    kind: CompiledIntentKind,
    sender: &str,
    counterparty: Option<&str>,
) -> String {
    if let Some(subject) = event.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let stripped = strip_reply_prefixes(subject);
        if !stripped.is_empty() {
            return truncate_chars(&stripped, 72);
        }
    }

    let first_line = event
        .body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("http"))
        .unwrap_or(event.body.trim());
    let cleaned = strip_reply_prefixes(first_line);

    if cleaned.chars().count() >= 4 && cleaned.chars().count() <= 68 {
        return cleaned;
    }
    if !cleaned.is_empty() {
        return truncate_chars(&cleaned, 64);
    }

    match kind {
        CompiledIntentKind::WaitingOnCommitment => {
            format!("Waiting on {}", counterparty.unwrap_or(sender))
        }
        CompiledIntentKind::ActionDeadlineTodo => format!("Follow up with {sender}"),
        _ => {
            let conv = event
                .display_title
                .as_deref()
                .or(event.conversation_title.as_deref())
                .unwrap_or(sender);
            format!("Sync: {conv}")
        }
    }
}

fn strip_reply_prefixes(mut s: &str) -> String {
    loop {
        let trimmed = s.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(idx) = ["re:", "fw:", "fwd:", "回复:", "回复：", "转发:", "转发："]
            .iter()
            .find_map(|p| lower.starts_with(p).then_some(p.len()))
        {
            s = &trimmed[idx..];
        } else {
            return trimmed.to_owned();
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn build_citation_notes(event: &InboxEvent, extra: Option<&str>) -> String {
    let sender = event
        .sender_name
        .as_deref()
        .or(event.sender_id.as_deref())
        .unwrap_or("unknown");
    let snippet = truncate_chars(&event.body.replace('\n', " "), 180);
    match extra.filter(|e| !e.trim().is_empty()) {
        Some(desc) => format!(
            "[aumn-hub:{} via {} from {}] {}\n{}",
            event.id,
            event.source,
            sender,
            snippet,
            truncate_chars(desc.trim(), 240)
        ),
        None => format!("[aumn-hub:{} via {} from {}] {}", event.id, event.source, sender, snippet),
    }
}
