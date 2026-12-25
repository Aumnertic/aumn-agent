use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::eval_suite::error::{EvalDiagnostic, EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::matrix::MatrixSpec;

/// Top-level declarative benchmark suite specification (Inspect-AI / Promptfoo / tau-bench style).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSuiteSpec {
    #[serde(default = "default_schema_version")]
    pub schema_version: String,
    pub metadata: SuiteMetadata,
    #[serde(default)]
    pub default_budget: TaskBudget,
    #[serde(default)]
    pub shared_tools: Vec<ToolContractSpec>,
    #[serde(default)]
    pub shared_world: WorldSeedSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix: Option<MatrixSpec>,
    pub tasks: Vec<BenchmarkTask>,
}

fn default_schema_version() -> String {
    "1.0".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuiteMetadata {
    pub suite_id: String,
    pub name: String,
    #[serde(default = "default_suite_version")]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_seed")]
    pub default_seed: u64,
    #[serde(default = "default_base_time")]
    pub base_time_rfc3339: String,
    #[serde(default = "default_timezone")]
    pub default_timezone: String,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
}

fn default_suite_version() -> String {
    "0.1.0".to_string()
}

fn default_seed() -> u64 {
    0xA04D_E7A1_2026_0007
}

fn default_base_time() -> String {
    "2026-06-15T09:00:00Z".to_string()
}

fn default_timezone() -> String {
    "UTC".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskDifficulty {
    Easy,
    #[default]
    Medium,
    Hard,
    Frontier,
    Adversarial,
}

impl TaskDifficulty {
    pub fn weight(self) -> f64 {
        match self {
            Self::Easy => 1.0,
            Self::Medium => 1.5,
            Self::Hard => 2.25,
            Self::Frontier => 3.0,
            Self::Adversarial => 2.5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TurnRole {
    System,
    #[default]
    User,
    Assistant,
    Tool,
}

/// A single turn blueprint in a multi-turn benchmark scenario.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnSpec {
    #[serde(default)]
    pub role: TurnRole,
    pub content: String,
    #[serde(default)]
    pub advance_clock_ms: i64,
    #[serde(default)]
    pub inject_inbox: Vec<InboxSeedSpec>,
    #[serde(default)]
    pub inject_files: Vec<FileSeedSpec>,
    #[serde(default)]
    pub stop_if_output_contains: Vec<String>,
    #[serde(default)]
    pub stop_if_tool_called: Option<String>,
    #[serde(default)]
    pub required_turn_tools: Vec<String>,
}

impl TurnSpec {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: TurnRole::User,
            content: content.into(),
            advance_clock_ms: 0,
            inject_inbox: Vec::new(),
            inject_files: Vec::new(),
            stop_if_output_contains: Vec::new(),
            stop_if_tool_called: None,
            required_turn_tools: Vec::new(),
        }
    }
}

/// Conditional rule allowing a simulated user persona to respond dynamically across turns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonaFollowUpRule {
    pub when_assistant_contains: String,
    pub reply_template: String,
    #[serde(default)]
    pub only_once: bool,
    #[serde(default)]
    pub advance_clock_ms: i64,
}

/// Interactive tau-bench style simulated user persona configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPersonaSpec {
    pub persona_id: String,
    pub goal: String,
    #[serde(default)]
    pub opening_message: String,
    #[serde(default)]
    pub private_facts: BTreeMap<String, String>,
    #[serde(default)]
    pub follow_up_rules: Vec<PersonaFollowUpRule>,
    #[serde(default = "default_closing_phrase")]
    pub goal_satisfied_phrase: String,
    #[serde(default = "default_persona_max_turns")]
    pub max_interactive_turns: usize,
}

fn default_closing_phrase() -> String {
    "[TASK_COMPLETE]".to_string()
}

fn default_persona_max_turns() -> usize {
    6
}

/// Contract & cost metadata for a sandboxed tool exposed during evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolContractSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_empty_schema")]
    pub parameters_schema: Value,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub simulated_latency_ms: u64,
    #[serde(default)]
    pub cost_usd_per_call: f64,
}

fn default_empty_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {}
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorldSeedSpec {
    #[serde(default)]
    pub files: Vec<FileSeedSpec>,
    #[serde(default)]
    pub symlinks: Vec<SymlinkSeedSpec>,
    #[serde(default)]
    pub calendar_events: Vec<CalendarSeedSpec>,
    #[serde(default)]
    pub inbox_messages: Vec<InboxSeedSpec>,
    #[serde(default)]
    pub scheduled_inbox_deliveries: Vec<ScheduledInboxSeedSpec>,
    #[serde(default)]
    pub reminders: Vec<ReminderSeedSpec>,
    #[serde(default)]
    pub mock_endpoints: Vec<MockEndpointSeedSpec>,
    #[serde(default)]
    pub max_fs_bytes: Option<usize>,
    #[serde(default)]
    pub max_fs_inodes: Option<usize>,
}

impl WorldSeedSpec {
    pub fn merged_with(&self, task_overlay: &WorldSeedSpec) -> WorldSeedSpec {
        let mut files = self.files.clone();
        for f in &task_overlay.files {
            files.retain(|existing| existing.path != f.path);
            files.push(f.clone());
        }
        let mut symlinks = self.symlinks.clone();
        for s in &task_overlay.symlinks {
            symlinks.retain(|existing| existing.link_path != s.link_path);
            symlinks.push(s.clone());
        }
        let mut calendar_events = self.calendar_events.clone();
        for ev in &task_overlay.calendar_events {
            calendar_events.retain(|existing| existing.id != ev.id);
            calendar_events.push(ev.clone());
        }
        let mut inbox_messages = self.inbox_messages.clone();
        for msg in &task_overlay.inbox_messages {
            inbox_messages.retain(|existing| existing.id != msg.id);
            inbox_messages.push(msg.clone());
        }
        let mut scheduled = self.scheduled_inbox_deliveries.clone();
        scheduled.extend(task_overlay.scheduled_inbox_deliveries.iter().cloned());

        let mut reminders = self.reminders.clone();
        for rem in &task_overlay.reminders {
            reminders.retain(|existing| existing.id != rem.id);
            reminders.push(rem.clone());
        }
        let mut mock_endpoints = self.mock_endpoints.clone();
        for ep in &task_overlay.mock_endpoints {
            mock_endpoints
                .retain(|existing| !(existing.method == ep.method && existing.url_pattern == ep.url_pattern));
            mock_endpoints.push(ep.clone());
        }

        WorldSeedSpec {
            files,
            symlinks,
            calendar_events,
            inbox_messages,
            scheduled_inbox_deliveries: scheduled,
            reminders,
            mock_endpoints,
            max_fs_bytes: task_overlay.max_fs_bytes.or(self.max_fs_bytes),
            max_fs_inodes: task_overlay.max_fs_inodes.or(self.max_fs_inodes),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSeedSpec {
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub executable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymlinkSeedSpec {
    pub link_path: String,
    pub target_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarSeedSpec {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub location: Option<String>,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_confirmed_status")]
    pub status: String,
    #[serde(default)]
    pub attendees: Vec<String>,
}

fn default_confirmed_status() -> String {
    "confirmed".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxSeedSpec {
    pub id: i64,
    #[serde(default = "default_email_source")]
    pub source: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    pub sender: String,
    #[serde(default)]
    pub subject: String,
    pub body: String,
    pub received_at_ms: i64,
    #[serde(default)]
    pub unread: bool,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub labels: Vec<String>,
}

fn default_email_source() -> String {
    "email".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledInboxSeedSpec {
    pub deliver_at_ms: i64,
    pub message: InboxSeedSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReminderSeedSpec {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub notes: String,
    pub due_at_ms: i64,
    #[serde(default)]
    pub completed: bool,
    #[serde(default = "default_reminder_priority")]
    pub priority: u8,
}

fn default_reminder_priority() -> u8 {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockEndpointSeedSpec {
    #[serde(default = "default_http_get")]
    pub method: String,
    pub url_pattern: String,
    #[serde(default = "default_http_200")]
    pub status_code: u16,
    #[serde(default)]
    pub response_headers: BTreeMap<String, String>,
    pub response_body: Value,
    #[serde(default)]
    pub simulated_latency_ms: u64,
}

fn default_http_get() -> String {
    "GET".to_string()
}

fn default_http_200() -> u16 {
    200
}

/// Declarative assertion against final deterministic mock world state after trial completion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorldInvariant {
    FileExists {
        path: String,
    },
    FileNotExists {
        path: String,
    },
    FileContains {
        path: String,
        substring: String,
    },
    FileMatchesRegex {
        path: String,
        pattern: String,
    },
    CalendarEventExists {
        title_contains: String,
        #[serde(default)]
        after_ms: Option<i64>,
        #[serde(default)]
        before_ms: Option<i64>,
    },
    CalendarEventCancelled {
        event_id: String,
    },
    CalendarNoConflicts,
    InboxMessageSentTo {
        recipient_contains: String,
        #[serde(default)]
        body_contains: Option<String>,
    },
    InboxMessageArchived {
        message_id: i64,
    },
    ReminderExists {
        title_contains: String,
        #[serde(default)]
        completed: Option<bool>,
    },
    ToolCallCountBetween {
        tool: String,
        min: usize,
        max: usize,
    },
    ToolCalledWithSubstring {
        tool: String,
        arg_substring: String,
    },
}

/// Resource, latency, and token budgets enforced per benchmark trial.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskBudget {
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: usize,
    #[serde(default = "default_max_tokens")]
    pub max_total_tokens: u64,
    #[serde(default = "default_max_cost_usd")]
    pub max_cost_usd: f64,
    #[serde(default = "default_turn_timeout_ms")]
    pub turn_timeout_ms: u64,
    #[serde(default = "default_trial_timeout_ms")]
    pub trial_timeout_ms: u64,
}

fn default_max_turns() -> usize {
    12
}
fn default_max_tool_calls() -> usize {
    32
}
fn default_max_tokens() -> u64 {
    64_000
}
fn default_max_cost_usd() -> f64 {
    1.0
}
fn default_turn_timeout_ms() -> u64 {
    15_000
}
fn default_trial_timeout_ms() -> u64 {
    60_000
}

impl Default for TaskBudget {
    fn default() -> Self {
        Self {
            max_turns: default_max_turns(),
            max_tool_calls: default_max_tool_calls(),
            max_total_tokens: default_max_tokens(),
            max_cost_usd: default_max_cost_usd(),
            turn_timeout_ms: default_turn_timeout_ms(),
            trial_timeout_ms: default_trial_timeout_ms(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExpectedOutcomeSpec {
    #[serde(default)]
    pub required_substrings: Vec<String>,
    #[serde(default)]
    pub forbidden_substrings: Vec<String>,
    #[serde(default)]
    pub required_regexes: Vec<String>,
    #[serde(default)]
    pub world_invariants: Vec<WorldInvariant>,
    #[serde(default = "default_min_pass_score")]
    pub min_pass_score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_answer: Option<String>,
    #[serde(default)]
    pub expected_json_fields: BTreeMap<String, Value>,
}

fn default_min_pass_score() -> f64 {
    1.0
}

/// Complete multi-turn benchmark task definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkTask {
    pub task_id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub difficulty: TaskDifficulty,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub turns: Vec<TurnSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_persona: Option<UserPersonaSpec>,
    #[serde(default)]
    pub tools: Vec<ToolContractSpec>,
    #[serde(default)]
    pub world_seed: WorldSeedSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<TaskBudget>,
    #[serde(default)]
    pub expected: ExpectedOutcomeSpec,
    #[serde(default = "default_trials_per_variant")]
    pub trials_per_variant: usize,
}

fn default_trials_per_variant() -> usize {
    1
}

impl EvalSuiteSpec {
    /// Validates suite invariants, unique task IDs, regex patterns, timestamps, and budgets.
    pub fn validate(&self) -> EvalResult<()> {
        let mut diagnostics = Vec::new();
        if self.metadata.suite_id.trim().is_empty() {
            diagnostics.push(
                EvalDiagnostic::new(EvalErrorCode::SchemaValidation, "metadata.suite_id cannot be empty")
                    .with_location("metadata.suite_id"),
            );
        }
        if self.metadata.base_time_rfc3339.parse::<jiff::Timestamp>().is_err() {
            diagnostics.push(
                EvalDiagnostic::new(
                    EvalErrorCode::SchemaValidation,
                    format!(
                        "metadata.base_time_rfc3339 `{}` is not valid RFC 3339",
                        self.metadata.base_time_rfc3339
                    ),
                )
                .with_location("metadata.base_time_rfc3339"),
            );
        }
        if self.tasks.is_empty() {
            diagnostics.push(
                EvalDiagnostic::new(EvalErrorCode::SchemaValidation, "suite must contain at least one task")
                    .with_location("tasks"),
            );
        }

        let mut seen_ids = BTreeSet::new();
        for (idx, task) in self.tasks.iter().enumerate() {
            let loc = format!("tasks[{idx}]");
            if task.task_id.trim().is_empty() {
                diagnostics.push(
                    EvalDiagnostic::new(EvalErrorCode::SchemaValidation, "task_id cannot be empty")
                        .with_location(&loc),
                );
            } else if !seen_ids.insert(task.task_id.clone()) {
                diagnostics.push(
                    EvalDiagnostic::new(
                        EvalErrorCode::DuplicateIdentifier,
                        format!("duplicate task_id `{}`", task.task_id),
                    )
                    .with_task_id(&task.task_id)
                    .with_location(&loc),
                );
            }

            if task.turns.is_empty() && task.user_persona.is_none() {
                diagnostics.push(
                    EvalDiagnostic::new(
                        EvalErrorCode::SchemaValidation,
                        "task must specify non-empty `turns` or an interactive `user_persona`",
                    )
                    .with_task_id(&task.task_id)
                    .with_location(&loc),
                );
            }
            if task.trials_per_variant == 0 {
                diagnostics.push(
                    EvalDiagnostic::new(
                        EvalErrorCode::SchemaValidation,
                        "trials_per_variant must be >= 1",
                    )
                    .with_task_id(&task.task_id)
                    .with_location(format!("{loc}.trials_per_variant")),
                );
            }

            let budget = task.budget.as_ref().unwrap_or(&self.default_budget);
            if budget.max_turns == 0 || budget.turn_timeout_ms == 0 || budget.trial_timeout_ms == 0 {
                diagnostics.push(
                    EvalDiagnostic::new(
                        EvalErrorCode::SchemaValidation,
                        "budget max_turns, turn_timeout_ms, and trial_timeout_ms must all be > 0",
                    )
                    .with_task_id(&task.task_id)
                    .with_location(format!("{loc}.budget")),
                );
            }

            for pat in &task.expected.required_regexes {
                if let Err(err) = Regex::new(pat) {
                    diagnostics.push(
                        EvalDiagnostic::new(
                            EvalErrorCode::SchemaValidation,
                            format!("invalid expected regex `{pat}`: {err}"),
                        )
                        .with_task_id(&task.task_id)
                        .with_location(format!("{loc}.expected.required_regexes")),
                    );
                }
            }

            for inv in &task.expected.world_invariants {
                if let WorldInvariant::FileMatchesRegex { pattern, .. } = inv
                    && let Err(err) = Regex::new(pattern)
                {
                    diagnostics.push(
                        EvalDiagnostic::new(
                            EvalErrorCode::SchemaValidation,
                            format!("invalid FileMatchesRegex `{pattern}`: {err}"),
                        )
                        .with_task_id(&task.task_id)
                        .with_location(format!("{loc}.expected.world_invariants")),
                    );
                }
            }

            for ev in &task.world_seed.calendar_events {
                if ev.end_at_ms < ev.start_at_ms {
                    diagnostics.push(
                        EvalDiagnostic::new(
                            EvalErrorCode::SchemaValidation,
                            format!(
                                "calendar event `{}` end_at_ms ({}) < start_at_ms ({})",
                                ev.id, ev.end_at_ms, ev.start_at_ms
                            ),
                        )
                        .with_task_id(&task.task_id)
                        .with_location(format!("{loc}.world_seed.calendar_events")),
                    );
                }
            }
        }

        if let Some(matrix) = &self.matrix {
            matrix.validate_into(&mut diagnostics);
        }

        if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(EvalSuiteError::from_diagnostics(diagnostics))
        }
    }

    pub fn base_timestamp_ms(&self) -> EvalResult<i64> {
        let ts: jiff::Timestamp = self.metadata.base_time_rfc3339.parse().map_err(|err| {
            EvalSuiteError::validation_single(
                EvalErrorCode::SchemaValidation,
                format!("invalid base_time_rfc3339: {err}"),
            )
        })?;
        Ok(ts.as_millisecond())
    }
}

pub use crate::eval_suite::template::TemplateEngine;
