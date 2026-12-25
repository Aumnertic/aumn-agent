//! Cross-Channel Participant Identity Resolver & Open-Thread History Harvester
//! pulling attendee interaction context from `aumn-hub` for upcoming `aumn-cal` meetings.

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use crate::cal_client::CalendarEvent;
use crate::inbox_client::InboxEvent;
use crate::trilogy_federation::inbox_to_cal::DraftProposalCluster;

fn email_or_handle_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,10}|@[A-Za-z0-9_.\p{Han}-]{2,32})")
            .expect("participant handle regex")
    })
}

/// Canonical cross-channel identity record for a meeting participant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticipantIdentity {
    pub canonical_key: String,
    pub display_name: String,
    pub email: Option<String>,
    pub channel_handles: BTreeSet<String>,
    pub observed_sources: BTreeSet<String>,
}

/// Open question or pending request sent by or involving a participant in `aumn-hub`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenThreadLoop {
    pub hub_event_id: i64,
    pub source: String,
    pub conversation_id: Option<String>,
    pub sender: String,
    pub occurred_at_ms: i64,
    pub excerpt: String,
    pub is_unanswered_question: bool,
    pub is_urgent: bool,
}

/// Rich interaction dossier for one attendee ahead of a meeting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParticipantContextSummary {
    pub identity: ParticipantIdentity,
    pub recent_message_count: usize,
    pub last_interaction_at_ms: Option<i64>,
    pub active_channels: Vec<String>,
    pub open_loops: Vec<OpenThreadLoop>,
    pub recent_topics: Vec<String>,
}

/// Cross-channel participant graph & open-thread harvester.
#[derive(Debug, Clone)]
pub struct ParticipantHistoryResolver {
    self_aliases: BTreeSet<String>,
    alias_directory: BTreeMap<String, String>,
    max_open_loops_per_person: usize,
}

impl Default for ParticipantHistoryResolver {
    fn default() -> Self {
        Self {
            self_aliases: BTreeSet::from(["aumn-agent-trilogy".to_owned(), "agent".to_owned()]),
            alias_directory: BTreeMap::new(),
            max_open_loops_per_person: 4,
        }
    }
}

impl ParticipantHistoryResolver {
    pub fn new(max_open_loops_per_person: usize) -> Self {
        Self {
            max_open_loops_per_person: max_open_loops_per_person.clamp(1, 16),
            ..Self::default()
        }
    }

    pub fn with_self_aliases<I, S>(mut self, aliases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for a in aliases {
            let clean = normalize_handle(&a.into());
            if !clean.is_empty() {
                self.self_aliases.insert(clean);
            }
        }
        self
    }

    /// Register an explicit cross-channel alias mapping (e.g. `"alice_slack"` -> `"alice@acme.com"`).
    pub fn register_alias(&mut self, alias: &str, canonical_key: &str) {
        let a = normalize_handle(alias);
        let c = normalize_handle(canonical_key);
        if !a.is_empty() && !c.is_empty() {
            self.alias_directory.insert(a, c);
        }
    }

    pub fn canonicalize_handle(&self, raw: &str) -> String {
        let norm = normalize_handle(raw);
        if let Some(mapped) = self.alias_directory.get(&norm) {
            return mapped.clone();
        }
        // Unify `alice@company.com` local-part when matching bare handle `alice` if registered.
        if let Some((local, _domain)) = norm.split_once('@')
            && let Some(mapped) = self.alias_directory.get(local)
        {
            return mapped.clone();
        }
        norm
    }

    pub fn is_self(&self, raw: &str) -> bool {
        let norm = normalize_handle(raw);
        let canon = self.canonicalize_handle(raw);
        self.self_aliases.contains(&norm) || self.self_aliases.contains(&canon)
    }

    /// Extract unique non-self attendee identities from a `CalendarEvent` and its optional
    /// correlated `DraftProposalCluster`.
    pub fn extract_event_participants(
        &self,
        event: &CalendarEvent,
        linked_cluster: Option<&DraftProposalCluster>,
    ) -> Vec<ParticipantIdentity> {
        let mut by_key: BTreeMap<String, ParticipantIdentity> = BTreeMap::new();

        let mut raw_candidates = Vec::new();
        if let Some(cl) = linked_cluster {
            raw_candidates.extend(cl.participants.iter().cloned());
        }
        for m in email_or_handle_re().find_iter(&format!("{}\n{}", event.title, event.description)) {
            raw_candidates.push(m.as_str().to_owned());
        }
        // Also extract `"1:1 with Alice"` / `"与张三对齐"` patterns from event title!
        if let Some(name) = extract_named_counterparty_from_title(&event.title) {
            raw_candidates.push(name);
        }

        for raw in raw_candidates {
            if self.is_self(&raw) {
                continue;
            }
            let key = self.canonicalize_handle(&raw);
            if key.is_empty() {
                continue;
            }
            let trimmed = raw.trim().trim_start_matches('@');
            let is_email = trimmed.contains('@') && trimmed.contains('.');
            let entry = by_key.entry(key.clone()).or_insert_with(|| ParticipantIdentity {
                canonical_key: key,
                display_name: humanize_display_name(trimmed),
                email: None,
                channel_handles: BTreeSet::new(),
                observed_sources: BTreeSet::new(),
            });
            if is_email && entry.email.is_none() {
                entry.email = Some(trimmed.to_ascii_lowercase());
            }
            entry.channel_handles.insert(trimmed.to_owned());
        }

        by_key.into_values().collect()
    }

    /// Aggregate recent `aumn-hub` messages into per-participant interaction summaries & open loops.
    pub fn build_participant_summaries(
        &self,
        participants: &[ParticipantIdentity],
        hub_history: &[InboxEvent],
    ) -> Vec<ParticipantContextSummary> {
        let mut sorted_events: Vec<&InboxEvent> = hub_history
            .iter()
            .filter(|e| e.policy.as_deref() != Some("mute"))
            .collect();
        sorted_events.sort_by_key(|e| std::cmp::Reverse(e.occurred_at_ms.unwrap_or(e.received_at_ms)));

        // Determine which conversations already have a self-authored reply after a message!
        let mut latest_self_reply_by_conv: BTreeMap<(String, String), i64> = BTreeMap::new();
        for ev in &sorted_events {
            let sender = ev.sender_id.as_deref().or(ev.sender_name.as_deref()).unwrap_or("");
            if self.is_self(sender)
                && let Some(cid) = ev.conversation_id.as_deref()
            {
                let ts = ev.occurred_at_ms.unwrap_or(ev.received_at_ms);
                let entry = latest_self_reply_by_conv
                    .entry((ev.source.clone(), cid.to_owned()))
                    .or_insert(0);
                *entry = (*entry).max(ts);
            }
        }

        let mut out = Vec::with_capacity(participants.len());
        for person in participants {
            let mut identity = person.clone();
            let mut msg_count = 0usize;
            let mut last_ts: Option<i64> = None;
            let mut open_loops = Vec::new();
            let mut topics = Vec::new();

            for ev in &sorted_events {
                if !event_involves_participant(ev, &identity, self) {
                    continue;
                }
                msg_count += 1;
                identity.observed_sources.insert(ev.source.clone());
                if let Some(sname) = ev.sender_name.as_deref().filter(|s| !s.trim().is_empty())
                    && ev.sender_id.as_deref().is_some_and(|sid| self.canonicalize_handle(sid) == identity.canonical_key)
                {
                    identity.display_name = sname.trim().to_owned();
                }

                let ts = ev.occurred_at_ms.unwrap_or(ev.received_at_ms);
                last_ts = Some(last_ts.map_or(ts, |prev| prev.max(ts)));

                if let Some(t) = ev
                    .title
                    .as_deref()
                    .or(ev.conversation_title.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && topics.len() < 4
                    && !topics.iter().any(|existing| existing == t)
                {
                    topics.push(t.to_owned());
                }

                let replied_after = ev
                    .conversation_id
                    .as_deref()
                    .and_then(|cid| latest_self_reply_by_conv.get(&(ev.source.clone(), cid.to_owned())))
                    .is_some_and(|&reply_ts| reply_ts > ts);

                let is_question = looks_like_question_or_ask(&ev.body);
                let is_urgent = ev.policy.as_deref() == Some("priority")
                    || ev.body.to_lowercase().contains("urgent")
                    || ev.body.contains("紧急")
                    || ev.body.contains("尽快");

                if open_loops.len() < self.max_open_loops_per_person && (!replied_after && (is_question || is_urgent)) {
                    open_loops.push(OpenThreadLoop {
                        hub_event_id: ev.id,
                        source: ev.source.clone(),
                        conversation_id: ev.conversation_id.clone(),
                        sender: ev
                            .sender_name
                            .as_deref()
                            .or(ev.sender_id.as_deref())
                            .unwrap_or(&identity.display_name)
                            .to_owned(),
                        occurred_at_ms: ts,
                        excerpt: single_line_excerpt(&ev.body, 140),
                        is_unanswered_question: is_question,
                        is_urgent,
                    });
                }
            }

            let active_channels: Vec<String> = identity.observed_sources.iter().cloned().collect();
            out.push(ParticipantContextSummary {
                identity,
                recent_message_count: msg_count,
                last_interaction_at_ms: last_ts,
                active_channels,
                open_loops,
                recent_topics: topics,
            });
        }
        out
    }
}

fn event_involves_participant(
    ev: &InboxEvent,
    person: &ParticipantIdentity,
    resolver: &ParticipantHistoryResolver,
) -> bool {
    for candidate in [ev.sender_id.as_deref(), ev.sender_name.as_deref()]
        .into_iter()
        .flatten()
    {
        let c_key = resolver.canonicalize_handle(candidate);
        if c_key == person.canonical_key {
            return true;
        }
        if let Some((local, _)) = person.canonical_key.split_once('@')
            && c_key == local
        {
            return true;
        }
    }
    let body_lower = ev.body.to_lowercase();
    person
        .channel_handles
        .iter()
        .any(|h| h.len() >= 3 && body_lower.contains(&h.to_lowercase()))
}

fn looks_like_question_or_ask(body: &str) -> bool {
    let lower = body.to_lowercase();
    body.contains('?')
        || body.contains('？')
        || [
            "could you", "can you", "please review", "any update", "thoughts on", "wdyt",
            "请问", "麻烦", "进展如何", "帮我看下", "能不能", "确认一下",
        ]
        .iter()
        .any(|k| lower.contains(k))
}

fn extract_named_counterparty_from_title(title: &str) -> Option<String> {
    let lower = title.to_lowercase();
    for marker in ["1:1 with ", "sync with ", "chat with ", "call with ", "meeting with "] {
        if let Some(pos) = lower.find(marker) {
            let tail = title[pos + marker.len()..].trim();
            let name: String = tail
                .split(['-', '|', '/', '(', '（', ':'])
                .next()?
                .trim()
                .to_owned();
            if name.chars().count() >= 2 && name.chars().count() <= 28 {
                return Some(name);
            }
        }
    }
    if let Some(rest) = title.strip_prefix('与').or_else(|| title.strip_prefix('和')) {
        for suffix in ["对齐", "沟通", "同步", "1:1", "会议", "讨论"] {
            if let Some(idx) = rest.find(suffix) {
                let name = rest[..idx].trim();
                if name.chars().count() >= 2 && name.chars().count() <= 16 {
                    return Some(name.to_owned());
                }
            }
        }
    }
    None
}

fn normalize_handle(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('@')
        .trim_start_matches("mailto:")
        .trim_matches(|c: char| matches!(c, '<' | '>' | '"' | '\''))
        .to_lowercase()
}

fn humanize_display_name(raw: &str) -> String {
    let base = raw.split('@').next().unwrap_or(raw);
    let words: Vec<String> = base
        .split(['.', '_', '-'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) if first.is_ascii_alphabetic() => {
                    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
                }
                Some(first) => format!("{first}{}", chars.as_str()),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        raw.to_owned()
    } else {
        words.join(" ")
    }
}

fn single_line_excerpt(s: &str, max_chars: usize) -> String {
    let clean = s.replace(['\r', '\n'], " ");
    let mut out = String::new();
    for (idx, ch) in clean.trim().chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
