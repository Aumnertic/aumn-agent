use std::sync::Arc;

pub mod advisor;
pub use advisor::{AskAdvisorArgs, AskAdvisorTool};
pub(crate) mod approval;
pub use approval::is_destructive_or_high_risk;
pub mod browser;
pub use browser::{BrowserTool, BrowserToolArgs};
mod cal;
pub use cal::CalTool;
mod calendar;
pub(crate) use calendar::LegacyTodoPosition;
pub use calendar::{CalendarQuickActArgs, CalendarQuickActTool};
pub mod cron;
pub use cron::{CronTool, CronToolArgs};
pub mod pty;
pub use pty::{PtyManager, PtyTool, PtyToolArgs};
pub mod schedule;
pub use schedule::{ScheduleTool, ScheduleToolArgs};

pub mod hooks;
pub use hooks::ManageHooksTool;
pub mod inbox;
pub use inbox::InboxTool;
pub mod inspect;
mod memory;
pub use memory::{MemoryReadArgs, MemoryReadTool, MemorySearchArgs, MemorySearchTool, MemoryTool};
pub mod tavily;
pub use tavily::{TavilySearchArgs, TavilySearchTool};
pub mod tracking;
pub use tracking::{TrackingTool, TrackingToolArgs};
pub mod workspace;
pub use workspace::{EditTool, ReadTool, ShellTool, WorkspacePolicy, WriteTool};

use anyhow::{Context, Result, bail};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cal_client::{CalClient, ProposalCalendarRequest};
use crate::config::AcpCoderBackend;
use crate::inbox_client::InboxClient;
use crate::store::{Store, now_ms};
use crate::subagents::SubagentRuntime;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AgentToolError(pub String);

impl From<anyhow::Error> for AgentToolError {
    fn from(err: anyhow::Error) -> Self {
        Self(format!("{err:#}"))
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct InboundToolCall(pub String);

impl rig_core::tool::ContextValue for InboundToolCall {
    const KEY: &'static str = "aumn.inbound_tool_call";
}

impl InboundToolCall {
    fn from_context(context: &ToolContext) -> Result<Option<String>, AgentToolError> {
        context
            .get::<Self>()
            .map(|key| key.map(|key| key.0))
            .map_err(|err| AgentToolError(err.to_string()))
    }
}

/// Forgiving timestamp parser supporting RFC 3339 (`2026-12-06T20:00:00+08:00`),
/// local civil datetime (`2026-12-06 20:00` or `2026-12-06T20:00`), or date (`2026-12-06`).
pub fn parse_flexible_time_ms(raw: &str, default_tz_name: &str) -> Result<i64> {
    let s = raw.trim();
    if let Ok(ts) = s.parse::<jiff::Timestamp>() {
        return Ok(ts.as_millisecond());
    }
    if let Ok(zoned) = s.parse::<jiff::Zoned>() {
        return Ok(zoned.timestamp().as_millisecond());
    }
    let tz = jiff::tz::TimeZone::get(default_tz_name).unwrap_or(jiff::tz::TimeZone::UTC);

    let normalized = s.replace(' ', "T");
    if let Ok(dt) = normalized.parse::<jiff::civil::DateTime>() {
        let zoned = dt
            .to_zoned(tz)
            .with_context(|| format!("ambiguous/invalid local datetime: {s}"))?;
        return Ok(zoned.timestamp().as_millisecond());
    }
    if let Ok(date) = s.parse::<jiff::civil::Date>() {
        let zoned = date
            .at(0, 0, 0, 0)
            .to_zoned(tz)
            .with_context(|| format!("invalid date: {s}"))?;
        return Ok(zoned.timestamp().as_millisecond());
    }
    bail!(
        "unrecognized datetime `{s}`: expected ISO-8601 / RFC3339 like `2026-12-06T20:00:00+08:00` or `YYYY-MM-DD HH:MM`"
    )
}

pub fn format_ms_in_tz(epoch_ms: i64, tz_name: &str) -> String {
    let Ok(ts) = jiff::Timestamp::from_millisecond(epoch_ms) else {
        return epoch_ms.to_string();
    };
    let tz = jiff::tz::TimeZone::get(tz_name).unwrap_or(jiff::tz::TimeZone::UTC);
    let z = ts.to_zoned(tz);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        z.year(),
        z.month() as u8,
        z.day(),
        z.hour(),
        z.minute()
    )
}

// ============================================================================
// Workers share the same read-only service tools. A disabled integration
// must not appear in schemas even when a worker was queued before a restart.
pub(crate) fn with_service_queries(
    mut builder: rig_agent::AgentBuilder,
    cfg: &crate::config::AgentConfig,
    inbox: &InboxClient,
    cal: &CalClient,
    timezone: &str,
) -> rig_agent::AgentBuilder {
    if cfg.hub.enabled {
        builder = builder
            .tool(InboxSearchTool {
                inbox: inbox.clone(),
            })
            .tool(InboxContextTool {
                inbox: inbox.clone(),
            });
    }
    if cfg.cal.enabled {
        builder = builder.tool(CalendarQueryTool {
            cal: cal.clone(),
            timezone: timezone.to_owned(),
        });
    }
    builder
}

// PART 1: MAIN AGENT INSTANT TOOLS (<10ms, ONLY BOUND ON AUTHENTICATED USER TURNS)
// ============================================================================

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct DispatchSubagentArgs {
    /// Subagent role: "assistant_worker" (multi-step inbox search and calendar scheduling)
    /// or "acp_coder" (sandbox repository coding/UI changes via ACP / Codex worktree).
    pub role: String,
    /// Optional coder backend for this task only. Omit to use the configured default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<AcpCoderBackend>,
    /// Short human-readable title of the background job.
    pub title: String,
    /// Detailed specification compiled by MainAgent (explicit constraints, time window, acceptance criteria).
    pub spec: String,
    /// Optional tags such as ["ui", "frontend", "calendar", "dingtalk"] for SpecEnricher.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional target git repository path when role == "acp_coder".
    #[serde(default)]
    pub repo_path: Option<String>,
    /// When `true`, keep the subagent session alive across multiple turns (`waiting_input` /
    /// `waiting_permission`) so MainAgent can send follow-up prompts, answer ACP permission requests,
    /// read streaming output, and explicitly close the session via `manage_subagents`.
    #[serde(default)]
    pub interactive: bool,
    /// Optional wait budget in milliseconds (`0..=30000`, default `2500`) when `interactive == true`
    /// to return the initial session state / permission request / first-turn reply inline.
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

#[derive(Clone)]
pub struct DispatchSubagentTool {
    pub runtime: Arc<SubagentRuntime>,
    pub origin_chat_id: Option<String>,
}

impl Tool for DispatchSubagentTool {
    const NAME: &'static str = "dispatch_subagent";
    type Args = DispatchSubagentArgs;
    type Output = serde_json::Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        let cfg = self.runtime.coder_config();
        if !cfg.enabled {
            return "Dispatch an assistant_worker for a multi-step task. Set interactive to keep a session open for follow-up input with manage_subagents.".into();
        }
        let enabled = cfg
            .enabled_backends()
            .iter()
            .map(|b| b.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Dispatch a background or interactive subagent (`assistant_worker` for inbox search and calendar scheduling, \
         or `acp_coder` for git repository coding). Set `interactive: true` to keep an ACP / multi-turn session alive \
         via `manage_subagents`. Only acp_coder accepts backend. Enabled: {enabled}. Default: {}. \
         Choose one per task. Use separate calls for independent tasks.",
            cfg.backend.as_str()
        )
    }

    fn parameters(&self) -> serde_json::Value {
        let mut schema = args_schema::<Self::Args>();
        if !self.runtime.coder_config().enabled {
            let properties = schema["properties"]
                .as_object_mut()
                .expect("dispatch argument schema");
            properties.remove("backend");
            properties.remove("repo_path");
            properties.insert(
                "role".into(),
                serde_json::json!({"type":"string","enum":["assistant_worker"]}),
            );
            return schema;
        }
        schema["properties"]["backend"] = serde_json::json!({
            "type": "string",
            "enum": self.runtime.coder_config().enabled_backends(),
            "description": "Optional for acp_coder only. Each task keeps its backend for its entire session."
        });
        schema
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let task_id = match InboundToolCall::from_context(context)? {
            Some(key) => format!(
                "sub_{:.32}",
                format!("{:x}", Sha256::digest(key.as_bytes()))
            ),
            None => format!("sub_{}", uuid::Uuid::now_v7().simple()),
        };
        if args.interactive {
            let wait_ms = args.wait_ms.unwrap_or(2_500).min(30_000);
            let (task_id, snap) = self
                .runtime
                .dispatch_interactive_once(
                    &task_id,
                    &args.role,
                    args.backend,
                    &args.title,
                    &args.spec,
                    &args.tags,
                    args.repo_path.as_deref(),
                    self.origin_chat_id.clone(),
                    wait_ms,
                )
                .await
                .map_err(AgentToolError::from)?;
            let status = match snap.state {
                crate::subagents::acp::InteractiveSubagentState::Completed => "completed",
                crate::subagents::acp::InteractiveSubagentState::Failed => "failed",
                crate::subagents::acp::InteractiveSubagentState::Cancelled => "cancelled",
                _ => "running",
            };
            let note = if status == "running" && snap.interactive {
                "Use manage_subagents with the same task_id to read_output, send_input, respond_permission or close."
            } else {
                "No active interactive session. Inspect the recorded task status before taking further action."
            };
            return Ok(serde_json::json!({
                "task_id": task_id,
                "role": args.role,
                "backend": self.runtime.inspect_task(&task_id)?.task.backend,
                "title": args.title,
                "interactive": true,
                "status": status,
                "session": snap,
                "note": note,
            }));
        }
        let task_id = self
            .runtime
            .dispatch_once(
                &task_id,
                &args.role,
                args.backend,
                &args.title,
                &args.spec,
                &args.tags,
                args.repo_path.as_deref(),
                self.origin_chat_id.clone(),
            )
            .map_err(AgentToolError::from)?;

        let task = self.runtime.inspect_task(&task_id)?.task;
        Ok(serde_json::json!({
            "task_id": task_id,
            "role": args.role,
            "backend": task.backend,
            "title": args.title,
            "interactive": false,
            "status": task.status,
            "note": "Use manage_subagents to inspect the task. Background results arrive in MainMailbox."
        }))
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ManageSubagentsArgs {
    /// Action:
    /// - `"list_running"` / `"list_recent"` / `"inspect"` / `"cancel"`
    /// - `"read_output"` (or `"poll"`): read latest streaming output / state of an interactive subagent
    /// - `"send_input"` (or `"prompt"` / `"reply"`): send a follow-up prompt when `state == "waiting_input"`
    /// - `"respond_permission"`: approve/reject or select an `option_id` when `state == "waiting_permission"`
    /// - `"close"` (or `"finish"`): gracefully close an active interactive subagent session
    pub action: String,
    /// Required for `"inspect"`, `"cancel"`, `"read_output"`, `"send_input"`, `"respond_permission"`, and `"close"`.
    #[serde(default)]
    pub task_id: Option<String>,
    /// Follow-up instruction text when `action == "send_input"`.
    #[serde(default)]
    pub input: Option<String>,
    /// Explicit ACP permission `optionId` when `action == "respond_permission"`.
    #[serde(default)]
    pub option_id: Option<String>,
    /// Convenience boolean (`true` selects an allow option, `false` selects a reject option) for `respond_permission`.
    #[serde(default)]
    pub approve: Option<bool>,
    /// Optional wait time in milliseconds (`0..=30000`) for interactive actions to settle on the next turn/pause.
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

#[derive(Deserialize)]
struct RawManageSubagentsArgs {
    action: String,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    option_id: Option<String>,
    #[serde(default)]
    approve: Option<bool>,
    #[serde(default)]
    wait_ms: Option<u64>,
}

impl<'de> Deserialize<'de> for ManageSubagentsArgs {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawManageSubagentsArgs::deserialize(deserializer)?;
        let input = match raw.input {
            Some(s) if !s.trim().is_empty() => Some(s),
            Some(empty) => raw.prompt.filter(|s| !s.trim().is_empty()).or(Some(empty)),
            None => raw.prompt,
        };
        Ok(Self {
            action: raw.action,
            task_id: raw.task_id,
            input,
            option_id: raw.option_id,
            approve: raw.approve,
            wait_ms: raw.wait_ms,
        })
    }
}

#[derive(Clone)]
pub struct ManageSubagentsTool {
    pub runtime: Arc<SubagentRuntime>,
}

impl Tool for ManageSubagentsTool {
    const NAME: &'static str = "manage_subagents";
    type Args = ManageSubagentsArgs;
    type Output = serde_json::Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "List, inspect, cancel, or interact with running subagents (`send_input`, `respond_permission`, `read_output`, `close`)."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        match args.action.trim() {
            "inspect" => {
                let tid = args
                    .task_id
                    .as_deref()
                    .ok_or_else(|| AgentToolError("task_id is required for inspect".into()))?;
                let inspected = self.runtime.inspect_task(tid)?;
                let mut val = serde_json::to_value(inspected).map_err(anyhow::Error::from)?;
                if let Some(snap) = self.runtime.interactive_snapshot(tid)
                    && let Some(obj) = val.as_object_mut()
                {
                    obj.insert(
                        "interactive_session".into(),
                        serde_json::to_value(snap).map_err(anyhow::Error::from)?,
                    );
                }
                Ok(val)
            }
            "read_output" | "poll" => {
                let tid = args
                    .task_id
                    .as_deref()
                    .ok_or_else(|| AgentToolError("task_id is required for read_output".into()))?;
                let wait_ms = args.wait_ms.unwrap_or(1_000).min(30_000);
                let snap = self
                    .runtime
                    .read_interactive_output(tid, wait_ms)
                    .await
                    .map_err(AgentToolError::from)?;
                Ok(serde_json::json!({
                    "task_id": tid,
                    "session": snap,
                }))
            }
            "send_input" | "prompt" | "reply" | "interact" => {
                let tid = args
                    .task_id
                    .as_deref()
                    .ok_or_else(|| AgentToolError("task_id is required for send_input".into()))?;
                let input = args
                    .input
                    .as_deref()
                    .ok_or_else(|| AgentToolError("`input` is required for send_input".into()))?;
                let wait_ms = args.wait_ms.unwrap_or(5_000).min(30_000);
                let key = InboundToolCall::from_context(context)?;
                let snap = self
                    .runtime
                    .send_interactive_input(tid, input, wait_ms, key.as_deref())
                    .await
                    .map_err(AgentToolError::from)?;
                Ok(serde_json::json!({
                    "task_id": tid,
                    "session": snap,
                }))
            }
            "respond_permission" | "permission" => {
                let tid = args.task_id.as_deref().ok_or_else(|| {
                    AgentToolError("task_id is required for respond_permission".into())
                })?;
                if args.option_id.is_none() && args.approve.is_none() {
                    return Err(AgentToolError(
                        "either `option_id` or `approve` (`true`/`false`) is required for respond_permission"
                            .into(),
                    ));
                }
                let wait_ms = args.wait_ms.unwrap_or(5_000).min(30_000);
                let key = InboundToolCall::from_context(context)?;
                let snap = self
                    .runtime
                    .respond_interactive_permission(
                        tid,
                        args.option_id,
                        args.approve,
                        wait_ms,
                        key.as_deref(),
                    )
                    .await
                    .map_err(AgentToolError::from)?;
                Ok(serde_json::json!({
                    "task_id": tid,
                    "session": snap,
                }))
            }
            "close" | "finish" => {
                let tid = args
                    .task_id
                    .as_deref()
                    .ok_or_else(|| AgentToolError("task_id is required for close".into()))?;
                let wait_ms = args.wait_ms.unwrap_or(3_000).min(10_000);
                let key = InboundToolCall::from_context(context)?;
                let snap = self
                    .runtime
                    .close_interactive(tid, wait_ms, key.as_deref())
                    .await
                    .map_err(AgentToolError::from)?;
                Ok(serde_json::json!({
                    "task_id": tid,
                    "closed": true,
                    "session": snap,
                }))
            }
            "cancel" => {
                let tid = args
                    .task_id
                    .as_deref()
                    .ok_or_else(|| AgentToolError("task_id is required for cancel".into()))?;
                let key = InboundToolCall::from_context(context)?;
                let cancelled = self.runtime.cancel_once(tid, key.as_deref())?;
                Ok(serde_json::json!({
                    "task_id": tid,
                    "cancelled": cancelled
                }))
            }
            "list_recent" => {
                let tasks = self.runtime.list_tasks(false, 10)?;
                Ok(serde_json::json!({ "tasks": tasks }))
            }
            _ => {
                let tasks = self.runtime.list_tasks(true, 20)?;
                Ok(serde_json::json!({ "running_tasks": tasks }))
            }
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ManageWatchRuleArgs {
    /// Operation: "add", "remove", "list", or "set_policy".
    pub op: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub keyword_regex: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub ttl_minutes: Option<i64>,
    #[serde(default)]
    pub rule_id: Option<i64>,
    #[serde(default)]
    pub policy: Option<String>,
}

#[derive(Clone)]
pub struct ManageWatchRuleTool {
    pub store: Store,
    pub inbox: InboxClient,
}

impl Tool for ManageWatchRuleTool {
    const NAME: &'static str = "manage_watch_rule";
    type Args = ManageWatchRuleArgs;
    type Output = serde_json::Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Add/remove/list dynamic break-glass `watch_rules` (instant alert when a watched group/keyword fires) \
         or update a conversation's notification `policy` in aumn-hub."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let operation = InboundToolCall::from_context(context)?;
        match args.op.as_str() {
            "add" => {
                if let Some(re) = &args.keyword_regex {
                    regex::Regex::new(re).map_err(|e| {
                        AgentToolError(format!("invalid keyword_regex `{re}`: {e}"))
                    })?;
                }
                let expires_at_ms = args
                    .ttl_minutes
                    .map(|m| now_ms().saturating_add(m.max(1).saturating_mul(60_000)));
                let rule = self.store.add_watch_rule_once(
                    operation.as_deref(),
                    args.source.as_deref(),
                    args.conversation_id.as_deref(),
                    args.keyword_regex.as_deref(),
                    args.note.as_deref().unwrap_or("用户临时盯群规则"),
                    expires_at_ms,
                )?;
                Ok(serde_json::json!({ "added_rule": rule }))
            }
            "remove" => {
                let id = args
                    .rule_id
                    .ok_or_else(|| AgentToolError("rule_id is required for remove".into()))?;
                let removed = self
                    .store
                    .remove_watch_rule_once(operation.as_deref(), id)?;
                Ok(serde_json::json!({ "rule_id": id, "removed": removed }))
            }
            "list" => {
                let rules = self.store.list_active_watch_rules(now_ms())?;
                Ok(serde_json::json!({ "active_rules": rules }))
            }
            "set_policy" => {
                let src = args
                    .source
                    .as_deref()
                    .ok_or_else(|| AgentToolError("source is required for set_policy".into()))?;
                let cid = args.conversation_id.as_deref().ok_or_else(|| {
                    AgentToolError("conversation_id is required for set_policy".into())
                })?;
                let inbox = operation
                    .as_deref()
                    .map_or_else(|| self.inbox.clone(), |key| self.inbox.with_write_key(key));
                let updated = inbox
                    .patch_conversation_policy(src, cid, args.policy.as_deref(), None)
                    .await?;
                Ok(serde_json::json!({ "updated_conversation": updated }))
            }
            other => Err(AgentToolError(format!(
                "unsupported manage_watch_rule op `{other}`"
            ))),
        }
    }
}

// ============================================================================
// PART 2: SUBAGENT DEEP TOOLS (assistant_worker & patrol)
// ============================================================================

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InboxSearchArgs {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone)]
pub struct InboxSearchTool {
    pub inbox: InboxClient,
}

impl Tool for InboxSearchTool {
    const NAME: &'static str = "inbox_search";
    type Args = InboxSearchArgs;
    type Output = serde_json::Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Search multi-source inbox messages in aumn-hub via FTS5 keywords, source, or conversation_id."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let limit = args.limit.unwrap_or(30).clamp(1, 100);
        let events = self
            .inbox
            .search_inbox(
                args.query.as_deref(),
                args.source.as_deref(),
                args.conversation_id.as_deref(),
                None,
                None,
                None,
                limit,
            )
            .await?;
        Ok(serde_json::json!({ "count": events.len(), "events": events }))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InboxContextArgs {
    pub source: String,
    pub conversation_id: String,
    #[serde(default)]
    pub around_id: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone)]
pub struct InboxContextTool {
    pub inbox: InboxClient,
}

impl Tool for InboxContextTool {
    const NAME: &'static str = "inbox_context";
    type Args = InboxContextArgs;
    type Output = serde_json::Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Fetch surrounding messages in the same conversation to verify whether group members changed their minds later."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let limit = args.limit.unwrap_or(25).clamp(1, 80);
        let events = self
            .inbox
            .inbox_context(&args.source, &args.conversation_id, args.around_id, limit)
            .await?;
        Ok(serde_json::json!({ "count": events.len(), "events": events }))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CalendarQueryArgs {
    pub from_time: String,
    pub to_time: String,
}

#[derive(Clone)]
pub struct CalendarQueryTool {
    pub cal: CalClient,
    pub timezone: String,
}

impl Tool for CalendarQueryTool {
    const NAME: &'static str = "calendar_query";
    type Args = CalendarQueryArgs;
    type Output = serde_json::Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Query confirmed and tentative calendar events within `[from_time, to_time]` to check free slots and conflicts."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let from_ms = parse_flexible_time_ms(&args.from_time, &self.timezone)?;
        let to_ms = parse_flexible_time_ms(&args.to_time, &self.timezone)?;
        let events = self
            .cal
            .list_events(from_ms, to_ms, Some(&["confirmed", "tentative"]))
            .await?;
        Ok(serde_json::json!({ "count": events.len(), "events": events }))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CalendarProposeArgs {
    pub title: String,
    pub start_at: String,
    pub end_at: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub event_kind: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub source_inbox_id: Option<i64>,
    #[serde(default)]
    pub external_id: Option<String>,
}

#[derive(Clone)]
pub struct CalendarProposeTool {
    pub cal: CalClient,
    pub timezone: String,
    pub store: Store,
    pub task_id: String,
}

impl Tool for CalendarProposeTool {
    const NAME: &'static str = "calendar_propose";
    type Args = CalendarProposeArgs;
    type Output = serde_json::Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Create a `tentative` calendar proposal in aumn-cal (never overwrites `confirmed` events; \
         the system automatically attaches an interactive approval card when your worker finishes)."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let start_at_ms = parse_flexible_time_ms(&args.start_at, &self.timezone)?;
        let end_at_ms = parse_flexible_time_ms(&args.end_at, &self.timezone)?;
        if end_at_ms < start_at_ms {
            return Err(AgentToolError(
                "end_at must be greater than or equal to start_at".into(),
            ));
        }
        let mut request = ProposalCalendarRequest {
            title: args.title,
            description: args.description,
            location: args.location,
            category: args.category.unwrap_or_else(|| "general".to_string()),
            event_kind: args.event_kind.unwrap_or_else(|| "span".to_string()),
            all_day: false,
            start_at_ms,
            end_at_ms,
            timezone: self.timezone.clone(),
            confidence: args.confidence,
            source_inbox_id: args.source_inbox_id,
            external_id: args.external_id,
        };
        let json = serde_json::to_vec(&request).map_err(anyhow::Error::from)?;
        let key = format!("worker:{}:{:x}", self.task_id, Sha256::digest(json));
        request.external_id.get_or_insert_with(|| key.clone());
        let prepared = self
            .store
            .prepare_worker_proposal(&self.task_id, &key, &request)?;
        let ev = prepared.resolve(&self.store, &self.cal).await?;
        Ok(serde_json::json!({ "proposed_event": ev }))
    }
}
