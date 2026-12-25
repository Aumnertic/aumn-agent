//! Post-Meeting Transcript / Notes Parser & Owner-Attributed Action-Item Extractor.
//!
//! Parses bilingual post-meeting notes, Markdown recaps, and chat bullet summaries into:
//! - Structured [`KeyMeetingDecision`] items
//! - [`ExtractedMeetingActionItem`]s classified into `SelfOwned` (`aumn-cal` `CalTodo`) vs
//!   `PeerOwned` (`aumn-agent` + `aumn-cal` waiting-on tracker), with parsed due timestamps
//!   and semantic deduplication against pre-existing open `CalTodo`s!

use std::collections::BTreeSet;

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use crate::cal_client::CalTodo;
use crate::trilogy_federation::inbox_to_cal::{
    BilingualTemporalParser, bilingual_jaccard_similarity,
};

/// Ownership classification of a post-meeting action item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "owner_kind", rename_all = "snake_case")]
pub enum ActionOwnerKind {
    SelfOwned,
    PeerOwned { owner_handle: String },
}

/// Key decision captured from post-meeting notes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMeetingDecision {
    pub summary: String,
    pub raw_line: String,
}

/// Structured action item extracted from post-meeting notes or transcript recap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedMeetingActionItem {
    pub title: String,
    pub owner: ActionOwnerKind,
    pub due_at_ms: Option<i64>,
    pub due_date: Option<String>,
    pub priority: i64,
    pub deduplicated_existing_todo_id: Option<String>,
}

/// Structured digest parsed from post-meeting notes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParsedPostMeetingNotes {
    pub decisions: Vec<KeyMeetingDecision>,
    pub action_items: Vec<ExtractedMeetingActionItem>,
    pub followup_summary_markdown: String,
}

struct NotesRegexes {
    checkbox_or_bullet: Regex,
    leading_owner_tag: Regex,
    inline_mention: Regex,
}

fn notes_regexes() -> &'static NotesRegexes {
    static RE: OnceLock<NotesRegexes> = OnceLock::new();
    RE.get_or_init(|| NotesRegexes {
        checkbox_or_bullet: Regex::new(r"^(?:[-*•]|\d+[.)])\s*(?:\[\s*[xX ]?\s*\]\s*)?(.*)$")
            .expect("bullet regex"),
        leading_owner_tag: Regex::new(
            r"(?i)^(?:action|ai|todo|待办|行动项)\s*(?:\(([^)]+)\)|\[([^\]]+)\])?\s*[:：]\s*(.+)$",
        )
        .expect("owner tag regex"),
        inline_mention: Regex::new(r"@([A-Za-z0-9_.\p{Han}-]{2,28})").expect("mention regex"),
    })
}

/// Bilingual post-meeting notes & action-item parser.
#[derive(Debug, Clone)]
pub struct PostMeetingNotesParser {
    temporal_parser: BilingualTemporalParser,
    self_aliases: BTreeSet<String>,
    dedup_jaccard_threshold: f64,
}

impl Default for PostMeetingNotesParser {
    fn default() -> Self {
        Self::new(BilingualTemporalParser::default())
    }
}

impl PostMeetingNotesParser {
    pub fn new(temporal_parser: BilingualTemporalParser) -> Self {
        Self {
            temporal_parser,
            self_aliases: BTreeSet::from([
                "me".to_owned(),
                "self".to_owned(),
                "i".to_owned(),
                "我".to_owned(),
                "本人".to_owned(),
            ]),
            dedup_jaccard_threshold: 0.55,
        }
    }

    pub fn with_self_aliases<I, S>(mut self, aliases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for a in aliases {
            let norm = a.into().trim().trim_start_matches('@').to_lowercase();
            if !norm.is_empty() {
                self.self_aliases.insert(norm);
            }
        }
        self
    }

    /// Parse raw post-meeting notes/recap text anchored at `meeting_end_ms`, deduplicating self-owned
    /// action items against `existing_open_todos`.
    pub fn parse(
        &self,
        event_title: &str,
        notes_text: &str,
        meeting_end_ms: i64,
        existing_open_todos: &[CalTodo],
    ) -> ParsedPostMeetingNotes {
        let re = notes_regexes();
        let mut decisions = Vec::new();
        let mut action_items = Vec::new();
        let mut in_actions_section = false;
        let mut in_decisions_section = false;

        for raw_line in notes_text.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with('#') || trimmed.ends_with(':') || trimmed.ends_with('：') {
                let hdr = trimmed.trim_start_matches('#').trim().to_lowercase();
                if ["action items", "actions", "next steps", "todos", "待办", "行动项", "后续动作"]
                    .iter()
                    .any(|k| hdr.contains(k))
                {
                    in_actions_section = true;
                    in_decisions_section = false;
                    continue;
                }
                if ["decisions", "agreed", "conclusions", "结论", "决议", "达成一致"]
                    .iter()
                    .any(|k| hdr.contains(k))
                {
                    in_decisions_section = true;
                    in_actions_section = false;
                    continue;
                }
            }

            // Completed checkbox `- [x] ...` is already done -> skip creating open todos!
            if trimmed.starts_with("- [x]") || trimmed.starts_with("- [X]") || trimmed.starts_with("* [x]") {
                continue;
            }

            // 1. Explicit decision prefixes (`Decision: ...`, `Agreed: ...`, `结论：...`, `决议：...`).
            if let Some(dec_text) = strip_decision_prefix(trimmed) {
                decisions.push(KeyMeetingDecision {
                    summary: dec_text,
                    raw_line: trimmed.to_owned(),
                });
                continue;
            }

            let unwrapped = re
                .checkbox_or_bullet
                .captures(trimmed)
                .and_then(|c| c.get(1).map(|m| m.as_str().trim()))
                .unwrap_or(trimmed);

            if in_decisions_section && !looks_like_explicit_action(unwrapped, re) {
                decisions.push(KeyMeetingDecision {
                    summary: unwrapped.to_owned(),
                    raw_line: trimmed.to_owned(),
                });
                continue;
            }

            // 2. Explicit or section-scoped action item!
            let is_checkbox = trimmed.contains("[ ]");
            if is_checkbox || in_actions_section || looks_like_explicit_action(unwrapped, re) {
                if let Some(item) =
                    self.extract_action_item_from_line(unwrapped, meeting_end_ms, existing_open_todos, re)
                {
                    action_items.push(item);
                }
            }
        }

        let followup_summary_markdown =
            render_post_meeting_recap_markdown(event_title, &decisions, &action_items);

        ParsedPostMeetingNotes {
            decisions,
            action_items,
            followup_summary_markdown,
        }
    }

    fn extract_action_item_from_line(
        &self,
        line: &str,
        meeting_end_ms: i64,
        existing_open_todos: &[CalTodo],
        re: &NotesRegexes,
    ) -> Option<ExtractedMeetingActionItem> {
        let mut explicit_owner: Option<String> = None;
        let mut task_body = line.trim().to_owned();

        if let Some(cap) = re.leading_owner_tag.captures(line) {
            explicit_owner = cap
                .get(1)
                .or_else(|| cap.get(2))
                .map(|m| m.as_str().trim().trim_start_matches('@').to_owned());
            task_body = cap[3].trim().to_owned();
        }

        if explicit_owner.is_none()
            && let Some(m) = re.inline_mention.captures(&task_body)
        {
            explicit_owner = Some(m[1].to_owned());
        }

        // Also detect `"Alice to draft..."` or `"张三负责..."` at start of bullet!
        if explicit_owner.is_none()
            && let Some((name, rest)) = detect_leading_person_verb(&task_body)
        {
            explicit_owner = Some(name);
            task_body = rest;
        }

        if task_body.chars().count() < 3 {
            return None;
        }

        let owner = match explicit_owner {
            None => ActionOwnerKind::SelfOwned,
            Some(ref h) if self.self_aliases.contains(&h.to_lowercase()) => {
                ActionOwnerKind::SelfOwned
            }
            Some(peer) => ActionOwnerKind::PeerOwned { owner_handle: peer },
        };

        let temporal = self.temporal_parser.parse_natural(&task_body, meeting_end_ms);
        let due_at_ms = temporal.as_ref().map(|t| t.start_at_ms);
        let due_date = temporal.as_ref().and_then(|t| t.due_date_civil().ok());

        let lower = task_body.to_lowercase();
        let priority = if ["p0", "urgent", "asap", "blocker", "紧急", "优先"]
            .iter()
            .any(|k| lower.contains(k))
        {
            1
        } else {
            2
        };

        let deduplicated_existing_todo_id = if owner == ActionOwnerKind::SelfOwned {
            existing_open_todos
                .iter()
                .filter(|t| t.status == "todo" || t.status == "tentative")
                .find(|t| bilingual_jaccard_similarity(&t.title, &task_body) >= self.dedup_jaccard_threshold)
                .map(|t| t.id.clone())
        } else {
            None
        };

        Some(ExtractedMeetingActionItem {
            title: task_body,
            owner,
            due_at_ms,
            due_date,
            priority,
            deduplicated_existing_todo_id,
        })
    }
}

fn strip_decision_prefix(line: &str) -> Option<String> {
    let lower = line.to_lowercase();
    for prefix in [
        "decision:", "agreed:", "resolved:", "conclusion:", "结论:", "结论：", "决议:", "决议：",
    ] {
        if lower.starts_with(prefix) {
            let rest = line[prefix.len()..].trim();
            if !rest.is_empty() {
                return Some(rest.to_owned());
            }
        }
    }
    None
}

fn looks_like_explicit_action(line: &str, re: &NotesRegexes) -> bool {
    if re.leading_owner_tag.is_match(line) || re.inline_mention.is_match(line) {
        return true;
    }
    let lower = line.to_lowercase();
    [
        "todo:", "action:", "follow up", "send ", "draft ", "prepare ", "schedule ",
        "待办", "跟进", "提交", "整理", "发送", "负责",
    ]
    .iter()
    .any(|k| lower.starts_with(k) || lower.contains(" by ") || line.contains("前完成"))
}

fn detect_leading_person_verb(line: &str) -> Option<(String, String)> {
    if let Some((person, rest)) = line.split_once("负责") {
        let p = person.trim();
        if (2..=10).contains(&p.chars().count()) && !p.contains(' ') {
            return Some((p.to_owned(), format!("{p}负责{}", rest.trim())));
        }
    }
    let mut words = line.splitn(3, ' ');
    let first = words.next()?;
    let second = words.next()?;
    let tail = words.next()?;
    let first_is_capitalized = first.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && first.chars().all(|c| c.is_ascii_alphabetic());
    if first_is_capitalized && second == "to" && !tail.is_empty() {
        return Some((first.to_owned(), line.to_owned()));
    }
    None
}

fn render_post_meeting_recap_markdown(
    event_title: &str,
    decisions: &[KeyMeetingDecision],
    actions: &[ExtractedMeetingActionItem],
) -> String {
    let mut md = format!("### 📝 Post-Meeting Recap: {event_title}\n");
    if !decisions.is_empty() {
        md.push_str("\n**Key Decisions**\n");
        for d in decisions {
            md.push_str(&format!("- {}\n", d.summary));
        }
    }
    if !actions.is_empty() {
        md.push_str("\n**Action Items**\n");
        for a in actions {
            let owner_tag = match &a.owner {
                ActionOwnerKind::SelfOwned => "self".to_owned(),
                ActionOwnerKind::PeerOwned { owner_handle } => format!("@{owner_handle}"),
            };
            let due_tag = a
                .due_date
                .as_deref()
                .map(|d| format!(" (due {d})"))
                .unwrap_or_default();
            md.push_str(&format!("- [ ] [{owner_tag}] {}{due_tag}\n", a.title));
        }
    }
    md
}
