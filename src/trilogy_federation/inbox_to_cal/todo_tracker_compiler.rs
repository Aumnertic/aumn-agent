//! Deadline Todo & Waiting-On Tracker Payload Compiler.
//!
//! Compiles actionable `aumn-hub` commitments into:
//! 1. Versioned `aumn-cal` `/v1/todos/proposals` payloads with automatic active `CalGoal` linking
//! 2. `WaitingOnTrackerDraft` records compatible with `aumn-agent`'s `TrackedItemRecord` ledger AND
//!    `aumn-cal`'s `/v1/tracking/sync` read-only board projection!

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::dedup_correlator::bilingual_jaccard_similarity;
use super::intent_extractor::ExtractedHubIntent;
use crate::cal_client::CalGoal;

const HOUR_MS: i64 = 3_600_000;

/// Compiled payload ready to submit to `aumn-cal` `POST /v1/todos/proposals`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledTodoProposal {
    pub title: String,
    pub notes: String,
    pub due_at_ms: Option<i64>,
    pub due_date: Option<String>,
    pub list_slug: String,
    pub priority: i64,
    pub goal_id: Option<String>,
    pub matched_goal_title: Option<String>,
    pub source_ref: String,
    pub source_hub_id: i64,
    pub confidence: f64,
}

impl CompiledTodoProposal {
    /// Render into the exact JSON envelope accepted by `aumn-cal` `/v1/todos/proposals` or `/v1/todos`.
    pub fn to_cal_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("title".to_owned(), json!(self.title));
        obj.insert("notes".to_owned(), json!(self.notes));
        obj.insert("list_slug".to_owned(), json!(self.list_slug));
        obj.insert("priority".to_owned(), json!(self.priority.clamp(1, 4)));
        obj.insert("source_ref".to_owned(), json!(self.source_ref));
        if let Some(at) = self.due_at_ms {
            obj.insert("due_at_ms".to_owned(), json!(at));
        }
        if let Some(d) = &self.due_date {
            obj.insert("due_date".to_owned(), json!(d));
        }
        if let Some(gid) = &self.goal_id {
            obj.insert("goal_id".to_owned(), json!(gid));
        }
        Value::Object(obj)
    }
}

/// Compiled waiting-on tracker specification linking an external counterparty's promise in `aumn-hub`
/// to `aumn-agent` tracking + `aumn-cal` `/v1/tracking/sync` + SLA escalation monitoring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitingOnTrackerDraft {
    pub item_id: String,
    pub title: String,
    pub counterparty: String,
    pub background: String,
    pub current_state: String,
    pub status: String,
    pub goal_id: Option<String>,
    pub source_hub_id: i64,
    pub source_channel: String,
    pub conversation_id: Option<String>,
    pub promised_due_at_ms: Option<i64>,
    pub sla_followup_at_ms: i64,
    pub priority: i64,
    pub refs: Vec<String>,
    pub created_at_ms: i64,
}

impl WaitingOnTrackerDraft {
    /// Convert into `aumn-cal` `POST /v1/tracking/sync` JSON payload (`SyncTrackedRequest`).
    pub fn to_cal_tracking_sync_json(&self) -> Value {
        let update_id = format!("upd_{}_1", self.item_id);
        let source_ref = format!("aumn-hub:{}", self.source_hub_id);
        json!({
            "item": {
                "item_id": self.item_id,
                "title": self.title,
                "background": self.background,
                "current_state": self.current_state,
                "status": self.status,
                "status_reason": Value::Null,
                "goal_id": self.goal_id,
                "cal_event_id": Value::Null,
                "cal_todo_id": Value::Null,
                "refs": self.refs,
                "created_at_ms": self.created_at_ms,
                "updated_at_ms": self.created_at_ms,
            },
            "updates": [
                {
                    "update_id": update_id,
                    "seq": 1,
                    "title": format!("Commitment captured from {}", self.counterparty),
                    "current_state": self.current_state,
                    "description": self.background,
                    "effective_at_ms": self.created_at_ms,
                    "created_at_ms": self.created_at_ms,
                    "source_kind": self.source_channel,
                    "source_event_id": self.source_hub_id.to_string(),
                    "source_ref": source_ref,
                    "notified": false,
                }
            ]
        })
    }
}

/// Configuration for [`TodoTrackerCompiler`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoTrackerCompilerConfig {
    pub default_todo_list_slug: String,
    /// Minimum bilingual Jaccard similarity (`0.0..=1.0`) to auto-link a todo/tracker to an active `CalGoal`.
    pub goal_match_threshold: f64,
    /// Default SLA follow-up window when a waiting-on promise has no explicit deadline (default: 48h).
    pub default_waiting_sla_hours: i64,
}

impl Default for TodoTrackerCompilerConfig {
    fn default() -> Self {
        Self {
            default_todo_list_slug: "inbox".to_owned(),
            goal_match_threshold: 0.24,
            default_waiting_sla_hours: 48,
        }
    }
}

/// Compiler transforming extracted `ActionDeadlineTodo` and `WaitingOnCommitment` intents into
/// structured `aumn-cal` and `aumn-agent` artifacts.
#[derive(Debug, Clone, Default)]
pub struct TodoTrackerCompiler {
    cfg: TodoTrackerCompilerConfig,
}

impl TodoTrackerCompiler {
    pub fn new(cfg: TodoTrackerCompilerConfig) -> Self {
        Self { cfg }
    }

    pub fn config(&self) -> &TodoTrackerCompilerConfig {
        &self.cfg
    }

    /// Compile an `ActionDeadlineTodo` intent into a [`CompiledTodoProposal`], auto-matching
    /// against active `CalGoal`s in `aumn-cal`.
    pub fn compile_todo(
        &self,
        intent: &ExtractedHubIntent,
        active_goals: &[CalGoal],
    ) -> CompiledTodoProposal {
        let (due_at_ms, due_date) = match &intent.temporal {
            Some(t) => (Some(t.start_at_ms), t.due_date_civil().ok()),
            None => (None, None),
        };

        let matched_goal = self.match_best_goal(
            &format!("{} {}", intent.synthesized_title, intent.summary_notes),
            active_goals,
        );

        let list_slug = if intent.priority <= 1 {
            "today".to_owned()
        } else {
            self.cfg.default_todo_list_slug.clone()
        };

        CompiledTodoProposal {
            title: intent.synthesized_title.clone(),
            notes: intent.summary_notes.clone(),
            due_at_ms,
            due_date,
            list_slug,
            priority: intent.priority.clamp(1, 4),
            goal_id: matched_goal.map(|g| g.id.clone()),
            matched_goal_title: matched_goal.map(|g| g.title.clone()),
            source_ref: format!("aumn-hub:{}", intent.hub_event_id),
            source_hub_id: intent.hub_event_id,
            confidence: intent.confidence,
        }
    }

    /// Compile a `WaitingOnCommitment` intent into a deterministic [`WaitingOnTrackerDraft`].
    pub fn compile_waiting_tracker(
        &self,
        intent: &ExtractedHubIntent,
        active_goals: &[CalGoal],
        now_ms: i64,
    ) -> WaitingOnTrackerDraft {
        let counterparty = intent
            .counterparty_owner
            .clone()
            .unwrap_or_else(|| intent.sender_display.clone());

        let seed = format!(
            "waiting:{}:{}:{}:{}",
            intent.source,
            intent.conversation_id.as_deref().unwrap_or("direct"),
            counterparty.to_lowercase(),
            intent.hub_event_id
        );
        let digest = format!("{:x}", Sha256::digest(seed.as_bytes()));
        let item_id = format!("trk_wait_{}", &digest[..16]);

        let promised_due_at_ms = intent.temporal.as_ref().map(|t| t.start_at_ms);
        let sla_followup_at_ms = match promised_due_at_ms {
            Some(due) if due > now_ms => due,
            _ => now_ms.saturating_add(self.cfg.default_waiting_sla_hours.max(4) * HOUR_MS),
        };

        let matched_goal = self.match_best_goal(
            &format!("{} {}", intent.synthesized_title, intent.summary_notes),
            active_goals,
        );
        let mut refs = vec![format!("aumn-hub:{}", intent.hub_event_id)];
        if let Some(cid) = &intent.conversation_id {
            refs.push(format!("conv:{}:{cid}", intent.source));
        }
        if let Some(g) = matched_goal {
            refs.push(format!("goal:{}", g.id));
        }

        let title = if intent.synthesized_title.to_lowercase().contains(&counterparty.to_lowercase()) {
            intent.synthesized_title.clone()
        } else {
            format!("[Waiting on {}] {}", counterparty, intent.synthesized_title)
        };

        WaitingOnTrackerDraft {
            item_id,
            title,
            counterparty: counterparty.clone(),
            background: intent.summary_notes.clone(),
            current_state: format!("Awaiting deliverable / reply from {counterparty}"),
            status: "active".to_owned(),
            goal_id: matched_goal.map(|g| g.id.clone()),
            source_hub_id: intent.hub_event_id,
            source_channel: intent.source.clone(),
            conversation_id: intent.conversation_id.clone(),
            promised_due_at_ms,
            sla_followup_at_ms,
            priority: intent.priority.clamp(1, 4),
            refs,
            created_at_ms: now_ms,
        }
    }

    fn match_best_goal<'a>(&self, text: &str, goals: &'a [CalGoal]) -> Option<&'a CalGoal> {
        let text_tokens = super::dedup_correlator::tokenize_bilingual_topic(text);
        if text_tokens.is_empty() {
            return None;
        }
        let mut best: Option<(&'a CalGoal, f64)> = None;
        for goal in goals.iter().filter(|g| g.status == "active" || g.status == "in_progress") {
            let mut corpus = format!("{} {}", goal.title, goal.summary);
            for ms in &goal.milestones {
                if !ms.done {
                    corpus.push(' ');
                    corpus.push_str(&ms.title);
                }
            }
            let jacc = bilingual_jaccard_similarity(text, &corpus);
            let title_tokens = super::dedup_correlator::tokenize_bilingual_topic(&goal.title);
            let title_cov = if title_tokens.is_empty() {
                0.0
            } else {
                text_tokens.intersection(&title_tokens).count() as f64 / title_tokens.len() as f64
            };
            let sim = 0.45 * jacc + 0.55 * title_cov;
            if sim >= self.cfg.goal_match_threshold && best.is_none_or(|(_, prev)| sim > prev) {
                best = Some((goal, sim));
            }
        }
        best.map(|(g, _)| g)
    }
}
