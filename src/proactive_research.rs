use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use jiff::{Timestamp, tz::TimeZone};
use rig_agent::AgentBuilder;
use rig_core::completion::OnUnsupported;
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::debug;

use crate::cal_client::{CalClient, CalendarEvent, ProposalCalendarRequest};
use crate::config::AgentConfig;
use crate::mailbox::wrap_untrusted_background_data;
use crate::main_agent::MainAgent;
use crate::patrol::{extract_json_object, parse_hhmm_minutes};
use crate::store::{
    NewProactivityReport, NewWakeupEvent, PROACTIVE_RESEARCH_EVENT_PREFIX, PRIORITY_ROUTINE_HOOK,
    Store, WakeupEventRecord, now_ms,
};
use crate::tools::schedule::ScheduleTool;
use crate::tools::tracking::TrackingTool;
use crate::tools::workspace::{EditTool, ReadTool, WorkspacePolicy, WriteTool};
use crate::tools::{
    AgentToolError, InboxContextTool, InboxSearchTool, MemoryReadTool, MemorySearchTool,
    TavilySearchTool, format_ms_in_tz, parse_flexible_time_ms,
};

const DEFAULT_PROACTIVE_RESEARCH_PROMPT: &str =
    include_str!("../config/prompts/proactive_research.md");
const KV_LAST_HEARTBEAT_MS: &str = "proactive_research.last_heartbeat_ms";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(from = "ArtifactInput")]
pub struct ProactiveArtifactEntry {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub summary: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ArtifactInput {
    Path(String),
    Detailed {
        path: String,
        #[serde(default)]
        summary: String,
    },
}

impl From<ArtifactInput> for ProactiveArtifactEntry {
    fn from(value: ArtifactInput) -> Self {
        match value {
            ArtifactInput::Path(path) => Self {
                path,
                summary: String::new(),
            },
            ArtifactInput::Detailed { path, summary } => Self { path, summary },
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProactiveResearchModelOutput {
    #[serde(default)]
    made_progress: Option<bool>,
    #[serde(default)]
    report_markdown: Option<String>,
    #[serde(default)]
    worth_handoff: Option<bool>,
    #[serde(default)]
    should_notify: Option<bool>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    summary_markdown: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    tracked_item_id: Option<String>,
    #[serde(default)]
    goal_id: Option<String>,
    #[serde(default)]
    artifacts: Vec<ProactiveArtifactEntry>,
    #[serde(default)]
    actions_taken: Vec<String>,
    #[serde(default)]
    urgent: bool,
}

/// Safe read + constructive `aumn-cal` tool for the Proactive Research Do-First Agent.
/// Permits reading agenda/events/todos/goals AND constructive creation/updates/tentative proposals,
/// while prohibiting destructive deletions or cancelling confirmed events.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CalProactiveArgs {
    /// Operation: `"agenda"`, `"events"`, `"list_goals"`, `"get_goal"`, `"add_goal"`, `"update_goal"`,
    /// `"toggle_goal_milestone"`, `"list_todos"`, `"add_todo"`, `"propose_todo"`, `"update_todo"`, or `"propose_event"`.
    pub op: String,
    #[serde(default)]
    pub goal_id: Option<String>,
    #[serde(default)]
    pub milestone_id: Option<String>,
    #[serde(default)]
    pub todo_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub horizon: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub target_date: Option<String>,
    #[serde(default)]
    pub due_date: Option<String>,
    #[serde(default)]
    pub progress_pct: Option<i64>,
    #[serde(default)]
    pub priority: Option<i64>,
    /// Whether the Todo matters for medium/long-term outcomes. If inferred, include `"important"` in `inferred_fields`.
    #[serde(default)]
    pub important: Option<bool>,
    /// Whether the Todo is time-sensitive or has a near deadline. If inferred, include `"urgent"` in `inferred_fields`.
    #[serde(default)]
    pub urgent: Option<bool>,
    /// Order-of-magnitude effort scale (not a timer): `"short"` = minutes-scale (分钟级), `"medium"` = hours-scale (小时级), `"long"` = days-scale (天级). If inferred, include `"size"` in `inferred_fields`.
    #[serde(default)]
    pub size: Option<String>,
    /// Cognitive load: `"easy"` | `"hard"`. If inferred, include `"difficulty"` in `inferred_fields`.
    #[serde(default)]
    pub difficulty: Option<String>,
    /// Recurrence rule: `"daily"` | `"weekdays"` | `"weekends"` | `"workdays"` | `"offdays"` or ISO weekday JSON array like `"[1,3,5]"`. Pass `""` on `update_todo` to clear.
    #[serde(default)]
    pub repeat_rule: Option<String>,
    /// Field names from `["important","urgent","size","difficulty","repeat_rule"]` inferred from context rather than stated explicitly.
    #[serde(default)]
    pub inferred_fields: Option<Vec<String>>,
    #[serde(default)]
    pub milestones: Option<Vec<Value>>,
    #[serde(default)]
    pub start_at: Option<String>,
    #[serde(default)]
    pub end_at: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub tracked_item_id: Option<String>,
}

#[derive(Clone)]
pub struct CalProactiveTool {
    pub cal: CalClient,
    pub timezone: String,
    pub created_proposals: Arc<std::sync::Mutex<Vec<CalendarEvent>>>,
}

impl Tool for CalProactiveTool {
    const NAME: &'static str = "cal";
    type Args = CalProactiveArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Read agenda/events/goals/todos or constructively create/update Goals, Todos (with 4D attributes important/urgent/size/difficulty, repeat_rule, and inferred_fields for model-inferred fields), and tentative calendar event proposals in aumn-cal (no destructive deletes)."
            .into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        self.execute(args).await.map_err(AgentToolError::from)
    }
}

impl CalProactiveTool {
    async fn execute(&self, args: CalProactiveArgs) -> Result<Value> {
        let now = now_ms();
        match args.op.trim() {
            "agenda" | "events" => {
                let start = match args.start_at.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => parse_flexible_time_ms(raw, &self.timezone)?,
                    None => now - 2 * 3_600_000,
                };
                let end = match args.end_at.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => parse_flexible_time_ms(raw, &self.timezone)?,
                    None => start + 7 * 86_400_000,
                };
                let events = self
                    .cal
                    .list_events(start, end, Some(&["confirmed", "tentative"]))
                    .await?;
                Ok(json!({ "count": events.len(), "events": events }))
            }
            "list_goals" | "goals" => {
                self.cal
                    .list_goals(
                        args.status.as_deref(),
                        args.horizon.as_deref(),
                        args.category.as_deref(),
                    )
                    .await
            }
            "get_goal" => {
                let gid = args
                    .goal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`goal_id` is required for `get_goal`"))?;
                self.cal.get_goal(gid).await
            }
            "add_goal" => {
                let title = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`title` is required for `add_goal`"))?;
                let mut body = json!({
                    "title": title,
                    "description": args.description.or(args.notes).unwrap_or_default(),
                    "horizon": args.horizon.unwrap_or_else(|| "quarter".into()),
                    "category": args.category.unwrap_or_else(|| "general".into()),
                });
                if let Some(td) = args.target_date {
                    body["target_date"] = json!(td);
                }
                if let Some(p) = args.priority {
                    body["priority"] = json!(p);
                }
                if let Some(ms) = args.milestones {
                    body["milestones"] = Value::Array(ms);
                }
                let created = self.cal.add_goal(&body).await?;
                Ok(json!({ "goal": created }))
            }
            "update_goal" => {
                let gid = args
                    .goal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`goal_id` is required for `update_goal`"))?;
                let mut patch = serde_json::Map::new();
                if let Some(t) = args.title {
                    patch.insert("title".into(), json!(t));
                }
                if let Some(d) = args.description.or(args.notes) {
                    patch.insert("description".into(), json!(d));
                }
                if let Some(td) = args.target_date {
                    patch.insert("target_date".into(), json!(td));
                }
                if let Some(pct) = args.progress_pct {
                    patch.insert("progress_pct".into(), json!(pct.clamp(0, 100)));
                }
                if let Some(ms) = args.milestones {
                    patch.insert("milestones".into(), Value::Array(ms));
                }
                let updated = self.cal.patch_goal(gid, Value::Object(patch), None).await?;
                Ok(json!({ "goal": updated }))
            }
            "toggle_goal_milestone" => {
                let gid = args
                    .goal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`goal_id` is required for `toggle_goal_milestone`"))?;
                let mid = args
                    .milestone_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        anyhow!("`milestone_id` is required for `toggle_goal_milestone`")
                    })?;
                let updated = self
                    .cal
                    .transition_goal(gid, "toggle_milestone", None, None, Some(mid))
                    .await?;
                Ok(json!({ "goal": updated }))
            }
            "list_todos" | "todos" => self.cal.list_todos(args.status.as_deref(), None).await,
            "add_todo" | "propose_todo" => {
                let title = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`title` is required for `{}`", args.op))?;
                let mut body = json!({
                    "title": title,
                    "notes": args.notes.or(args.description).unwrap_or_default(),
                    "list_slug": "inbox",
                });
                if let Some(gid) = args.goal_id {
                    body["goal_id"] = json!(gid);
                }
                if let Some(tid) = args.tracked_item_id {
                    body["tracked_item_id"] = json!(tid);
                }
                if let Some(dd) = args.due_date.or(args.target_date) {
                    body["due_date"] = json!(dd);
                }
                if let Some(p) = args.priority {
                    body["priority"] = json!(p);
                }
                if let Some(v) = args.important {
                    body["important"] = json!(v);
                }
                if let Some(v) = args.urgent {
                    body["urgent"] = json!(v);
                }
                if let Some(v) = args.size.as_deref() {
                    body["size"] = json!(crate::cal_client::validate_todo_size(v)?);
                }
                if let Some(v) = args.difficulty.as_deref() {
                    body["difficulty"] = json!(crate::cal_client::validate_todo_difficulty(v)?);
                }
                if let Some(v) = args.repeat_rule.as_deref().map(str::trim)
                    && !v.is_empty()
                {
                    body["repeat_rule"] = json!(crate::cal_client::canonicalize_repeat_rule(v)?);
                }
                if let Some(fields) = &args.inferred_fields {
                    let canon = crate::cal_client::canonicalize_inferred_fields(fields)?;
                    if !canon.is_empty() {
                        body["inferred_fields"] = json!(canon);
                    }
                }
                let todo = if args.op.trim() == "propose_todo" {
                    self.cal.propose_todo(&body).await?
                } else {
                    self.cal.add_todo(&body).await?
                };
                Ok(json!({ "todo": todo }))
            }
            "update_todo" => {
                let tid = args
                    .todo_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`todo_id` is required for `update_todo`"))?;
                let mut patch = serde_json::Map::new();
                if let Some(t) = args.title {
                    patch.insert("title".into(), json!(t));
                }
                if let Some(n) = args.notes.or(args.description) {
                    patch.insert("notes".into(), json!(n));
                }
                if let Some(dd) = args.due_date.or(args.target_date) {
                    patch.insert("due_date".into(), json!(dd));
                }
                if let Some(gid) = args.goal_id {
                    patch.insert("goal_id".into(), json!(gid));
                }
                if let Some(v) = args.important {
                    patch.insert("important".into(), json!(v));
                }
                if let Some(v) = args.urgent {
                    patch.insert("urgent".into(), json!(v));
                }
                if let Some(v) = args.size.as_deref() {
                    patch.insert("size".into(), json!(crate::cal_client::validate_todo_size(v)?));
                }
                if let Some(v) = args.difficulty.as_deref() {
                    patch.insert(
                        "difficulty".into(),
                        json!(crate::cal_client::validate_todo_difficulty(v)?),
                    );
                }
                if let Some(v) = args.repeat_rule.as_deref() {
                    let raw = v.trim();
                    if raw.is_empty() {
                        patch.insert("repeat_rule".into(), Value::Null);
                    } else {
                        patch.insert(
                            "repeat_rule".into(),
                            json!(crate::cal_client::canonicalize_repeat_rule(raw)?),
                        );
                    }
                }
                if let Some(fields) = &args.inferred_fields {
                    patch.insert(
                        "inferred_fields".into(),
                        json!(crate::cal_client::canonicalize_inferred_fields(fields)?),
                    );
                }
                let updated = self.cal.patch_todo(tid, Value::Object(patch), None).await?;
                Ok(json!({ "todo": updated }))
            }
            "propose_event" | "propose" => {
                let title = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`title` is required for `propose_event`"))?;
                let start_raw = args
                    .start_at
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`start_at` is required for `propose_event`"))?;
                let start_ms = parse_flexible_time_ms(start_raw, &self.timezone)?;
                let end_ms = match args.end_at.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => parse_flexible_time_ms(raw, &self.timezone)?,
                    None => start_ms + 3_600_000,
                };
                let ev = self
                    .cal
                    .propose_event(&ProposalCalendarRequest {
                        title: title.to_owned(),
                        description: args.description.or(args.notes),
                        location: args.location,
                        category: args.category.unwrap_or_else(|| "general".into()),
                        event_kind: "span".into(),
                        start_at_ms: start_ms,
                        end_at_ms: end_ms.max(start_ms + 60_000),
                        all_day: false,
                        timezone: self.timezone.clone(),
                        confidence: Some(0.85),
                        source_inbox_id: None,
                        external_id: None,
                    })
                    .await?;
                self.created_proposals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(ev.clone());
                Ok(json!({ "proposed_event": ev }))
            }
            other => bail!(
                "unsupported proactive cal op `{other}` (destructive delete/cancel ops are disallowed in background research)"
            ),
        }
    }
}

pub fn is_timestamp_in_quiet_hours(cfg: &AgentConfig, at_ms: i64) -> bool {
    let Ok(tz) = TimeZone::get(&cfg.timezone) else {
        return false;
    };
    let Some(start_min) = parse_hhmm_minutes(&cfg.patrol.quiet_hours_start) else {
        return false;
    };
    let Some(end_min) = parse_hhmm_minutes(&cfg.patrol.quiet_hours_end) else {
        return false;
    };
    if start_min == end_min {
        return false;
    }
    let Ok(ts) = Timestamp::from_millisecond(at_ms) else {
        return false;
    };
    let zoned = ts.to_zoned(tz);
    let now_min = i32::from(zoned.hour()) * 60 + i32::from(zoned.minute());
    if start_min < end_min {
        now_min >= start_min && now_min < end_min
    } else {
        now_min >= start_min || now_min < end_min
    }
}

pub fn enqueue_proactive_research_if_due(
    cfg: &AgentConfig,
    store: &Store,
    at_ms: i64,
) -> Result<bool> {
    if !cfg.research.enabled || cfg.models.research.is_disabled() {
        return Ok(false);
    }
    if cfg.research.respect_quiet_hours && is_timestamp_in_quiet_hours(cfg, at_ms) {
        return Ok(false);
    }
    let interval_ms =
        i64::try_from(cfg.research.interval_secs.max(10).saturating_mul(1_000)).unwrap_or(i64::MAX);
    let last_raw = store.get_kv(KV_LAST_HEARTBEAT_MS)?;
    let last_ms = last_raw
        .as_deref()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if last_raw.is_none() && store.list_tracked_items(Some("active"), None, 1)?.is_empty() {
        store.set_kv(KV_LAST_HEARTBEAT_MS, &at_ms.to_string())?;
        return Ok(false);
    }
    if last_ms > 0 && at_ms.saturating_sub(last_ms) < interval_ms {
        return Ok(false);
    }
    let slot_ms = (at_ms / 1_000) * 1_000;
    let enqueued = store.enqueue_wakeup_event(&NewWakeupEvent {
        event_id: format!("{PROACTIVE_RESEARCH_EVENT_PREFIX}{slot_ms}"),
        source_kind: "timer_task".into(),
        priority: PRIORITY_ROUTINE_HOOK,
        channel: None,
        chat_id: None,
        coalesce_key: Some("proactive_research:heartbeat".into()),
        respect_quiet: cfg.research.respect_quiet_hours,
        payload_json: json!({ "triggered_at_ms": at_ms }).to_string(),
        debounce_ms: 0,
        max_coalesce_ms: 0,
        available_at_ms: Some(at_ms),
    })?;
    if enqueued {
        store.set_kv(KV_LAST_HEARTBEAT_MS, &at_ms.to_string())?;
    }
    Ok(enqueued)
}

pub async fn execute_proactive_research_wakeup(
    cfg: &AgentConfig,
    store: &Store,
    main_agent: &MainAgent,
    record: &WakeupEventRecord,
) -> Result<()> {
    if !cfg.research.enabled || cfg.models.research.is_disabled() {
        return Ok(());
    }
    let now = now_ms();
    if cfg.research.respect_quiet_hours && is_timestamp_in_quiet_hours(cfg, now) {
        return Ok(());
    }
    let report_id = format!("proact_{}", record.event_id.replace(':', "_"));
    if store.get_proactivity_report(&report_id)?.is_some() {
        return Ok(());
    }

    let tz = TimeZone::get(&cfg.timezone).unwrap_or(TimeZone::UTC);
    let today_date = Timestamp::from_millisecond(now)?.to_zoned(tz).date().to_string();

    if store.global_proactive_research_runs_on_date(&today_date)? >= cfg.research.max_daily_runs {
        debug!(today_date, "proactive research daily global budget exhausted");
        return Ok(());
    }

    let cal = main_agent.cal_ref();
    let inbox = main_agent.inbox_ref();

    // One-way authoritative reconciliation of local tracked_items -> aumn-cal read-only board
    if store.cal_client().is_some() {
        cal.reconcile_tracked_items_to_cal_best_effort(store).await;
    }

    // 1. Gather candidate evidence (zero-token pre-triage!)
    let (target_channel, target_chat_id) = main_agent.resolve_default_proactive_destination();
    let mut active_items: Vec<_> = if cfg.tracking.enabled {
        store.list_tracked_items_scoped(
            Some("active"),
            None,
            target_channel.as_deref(),
            target_chat_id.as_deref(),
            30,
        )?
    } else {
        Vec::new()
    };

    let mut active_goals: Vec<Value> = Vec::new();
    let mut open_todos: Vec<Value> = Vec::new();
    let mut upcoming_events: Vec<CalendarEvent> = Vec::new();
    if cfg.cal.enabled && cfg.research.include_cal_goals {
        if let Ok(goals_val) = cal.list_goals(Some("active"), None, None).await {
            if let Some(arr) = goals_val
                .get("goals")
                .or_else(|| goals_val.get("items"))
                .and_then(Value::as_array)
            {
                active_goals = arr.clone();
            } else if let Some(arr) = goals_val.as_array() {
                active_goals = arr.clone();
            }
        }
        if let Ok(todos_val) = cal.list_todos(Some("open"), None).await {
            if let Some(arr) = todos_val
                .get("todos")
                .or_else(|| todos_val.get("items"))
                .and_then(Value::as_array)
            {
                open_todos = arr.iter().take(20).cloned().collect();
            } else if let Some(arr) = todos_val.as_array() {
                open_todos = arr.iter().take(20).cloned().collect();
            }
        }
        if let Ok(evs) = cal
            .list_events(
                now - 3_600_000,
                now + 48 * 3_600_000,
                Some(&["confirmed", "tentative"]),
            )
            .await
        {
            upcoming_events = evs;
        }
    }

    let recent_inbox = if cfg.hub.enabled {
        inbox
            .search_inbox(None, None, None, None, None, None, 25)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let latest_inbox_marker = recent_inbox
        .iter()
        .map(|e| e.id)
        .max()
        .map(|id| format!("inbox:{id}"));

    // Enroll and check cooldown/clue resets for active tracked items & Goals
    let mut eligible_subjects: Vec<(String, String, Option<String>)> = Vec::new();
    let per_item_cap = i64::try_from(cfg.research.max_daily_runs_per_item).unwrap_or(i64::MAX);
    if per_item_cap == 0 {
        return Ok(());
    }

    let due = |kind: &str, id: &str, marker: Option<&str>| -> Result<bool> {
        let Some(state) = store.get_proactive_research_state(kind, id)? else {
            return Ok(kind != "tracked_item" || cfg.research.default_bind_tracking);
        };
        let new_clue = marker.is_some() && state.last_clue_marker.as_deref() != marker;
        if new_clue {
            store.reset_proactive_research_cooldown(kind, id, marker, now)?;
        }
        let under_budget = state.daily_date != today_date || state.daily_run_count < per_item_cap;
        Ok(under_budget && (new_clue || state.cooldown_until_ms <= now))
    };

    for item in &active_items {
        let title_lower = item.title.to_lowercase();
        let matching_inbox_id = recent_inbox
            .iter()
            .filter(|ev| ev.body.to_lowercase().contains(&title_lower))
            .map(|ev| ev.id)
            .max();
        let clue_marker = matching_inbox_id.map(|id| format!("inbox:{id}"));
        if due("tracked_item", &item.item_id, clue_marker.as_deref())? {
            eligible_subjects.push(("tracked_item".into(), item.item_id.clone(), clue_marker));
        }
    }

    for goal in &active_goals {
        let Some(gid) = goal
            .get("id")
            .or_else(|| goal.get("goal_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let g_updated = goal
            .get("updated_at_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let clue_marker = Some(format!("goal_upd:{g_updated}"));
        if due("cal_goal", gid, clue_marker.as_deref())? {
            eligible_subjects.push(("cal_goal".into(), gid.to_owned(), clue_marker));
        }
    }

    // Ambient due todos / upcoming events / unread digest check when no specific item or goal is active
    if eligible_subjects.is_empty()
        && (!open_todos.is_empty() || !recent_inbox.is_empty() || !upcoming_events.is_empty())
    {
        let ambient_marker = Some(format!(
            "todos:{}:event:{}:{}",
            open_todos.len(),
            upcoming_events
                .first()
                .map_or("", |event| event.id.as_str()),
            latest_inbox_marker.as_deref().unwrap_or("none")
        ));
        if due("ambient", "global", ambient_marker.as_deref())? {
            eligible_subjects.push(("ambient".into(), "global".into(), ambient_marker));
        }
    }

    // Zero-token fast exit when nothing is due or eligible!
    if eligible_subjects.is_empty() {
        debug!("proactive research pre-triage: zero eligible subjects; skipping LLM call");
        return Ok(());
    }

    // Keep cooling, capped and opted-out items out of the model's work list.
    active_items.retain(|item| {
        eligible_subjects
            .iter()
            .any(|(kind, id, _)| kind == "tracked_item" && *id == item.item_id)
    });
    active_goals.retain(|goal| {
        let gid = goal
            .get("id")
            .or_else(|| goal.get("goal_id"))
            .and_then(Value::as_str)
            .map(str::trim);
        eligible_subjects
            .iter()
            .any(|(kind, id, _)| kind == "cal_goal" && Some(id.as_str()) == gid)
    });

    let models = main_agent.models_ref();
    let model = models.research_model()?;
    let mut preamble =
        cfg.read_prompt(&cfg.research.prompt_file, DEFAULT_PROACTIVE_RESEARCH_PROMPT);
    main_agent
        .memory_ref()
        .append_research_context(&mut preamble);
    let max_turns = cfg.models.research.max_tool_turns.clamp(2, 24);
    let workspace_policy = Arc::new(WorkspacePolicy::background(cfg));
    let workspace_root = workspace_policy.default_cwd().ok();
    let created_proposals = Arc::new(std::sync::Mutex::new(Vec::new()));

    let mut builder = AgentBuilder::new(model)
        .name("aumn-proactive-research")
        .preamble(&preamble)
        .temperature(cfg.models.research.temperature)
        .on_unsupported(OnUnsupported::Ignore)
        .default_max_turns(max_turns);
    if cfg.hub.enabled {
        builder = builder
            .tool(InboxSearchTool {
                inbox: inbox.clone(),
            })
            .tool(InboxContextTool {
                inbox: inbox.clone(),
            });
    }
    builder = builder
        .tool(MemorySearchTool {
            memory: Arc::clone(main_agent.memory_ref()),
        })
        .tool(MemoryReadTool {
            memory: Arc::clone(main_agent.memory_ref()),
        })
        .tool(ReadTool {
            policy: Arc::clone(&workspace_policy),
        })
        .tool(WriteTool {
            policy: Arc::clone(&workspace_policy),
            store: None,
        })
        .tool(EditTool {
            policy: Arc::clone(&workspace_policy),
            store: None,
        });
    if cfg.cal.enabled {
        builder = builder.tool(CalProactiveTool {
            cal: cal.clone(),
            timezone: cfg.timezone.clone(),
            created_proposals: Arc::clone(&created_proposals),
        });
    }
    if let Some(effort) = models.research_reasoning() {
        builder = builder.reasoning(effort);
    }
    if cfg.tracking.enabled {
        builder = builder.tool(TrackingTool {
            store: store.clone(),
            timezone: cfg.timezone.clone(),
            origin_channel: target_channel.clone(),
            origin_chat_id: target_chat_id.clone(),
            scheduler_enabled: cfg.scheduler.enabled,
            static_cron_tasks: cfg.scheduler.cron_tasks.clone(),
            hooks_enabled: cfg.hooks.enabled,
            patrol_enabled: cfg.hub.enabled && cfg.patrol.enabled,
            hooks_seed_builtins: cfg.hooks.seed_builtins,
            default_bind_tracking: cfg.research.default_bind_tracking,
        });
    }
    if cfg.research.auto_schedule_followup && cfg.scheduler.enabled {
        builder = builder.tool(ScheduleTool {
            store: store.clone(),
            default_timezone: cfg.timezone.clone(),
            static_tasks: cfg.scheduler.cron_tasks.clone(),
            origin_channel: target_channel.clone(),
            origin_chat_id: target_chat_id.clone(),
            workspace_root: workspace_root.clone(),
        });
    }
    if cfg.tavily.is_configured() {
        builder = builder.tool(TavilySearchTool::new(cfg.tavily.clone()));
    }

    let mcp_tools = main_agent
        .mcp_ref()
        .dynamic_tools_for("proactive_research", "proactive background research and do-first preparation")
        .await;
    if !mcp_tools.is_empty() {
        builder = builder.dynamic_tools(mcp_tools);
    }

    let agent = builder.build();

    let snapshot_json = json!({
        "current_local_time": format_ms_in_tz(now, &cfg.timezone),
        "timezone": cfg.timezone,
        "workspace_default_dir": workspace_root,
        "eligible_subjects": eligible_subjects.iter().map(|(k, id, _)| json!({"kind": k, "id": id})).collect::<Vec<_>>(),
        "active_tracked_items": active_items,
        "active_cal_goals": active_goals,
        "open_cal_todos": open_todos,
        "upcoming_48h_events": upcoming_events,
        "recent_inbox_clues": recent_inbox.iter().take(15).map(|e| json!({
            "id": e.id,
            "source": e.source,
            "conversation": e.conversation_title,
            "sender": e.sender_name,
            "text": e.body,
            "timestamp_ms": e.occurred_at_ms.unwrap_or(e.received_at_ms),
        })).collect::<Vec<_>>(),
    });

    let prompt = format!(
        "从 eligible_subjects 选一个重点。结合当前情况，查清一个会影响本人选择的问题，或推进已有委托。\
         返回所选 tracked_item_id 或 goal_id 和规定的 JSON 报告。值得稍后告诉他的结果也交给主 Agent。\n\n{}",
        wrap_untrusted_background_data(&serde_json::to_string_pretty(&snapshot_json)?),
    );

    // Even a failed tool loop can consume tokens. Reserve before starting,
    // then account for the chosen subject once we know what was researched.
    if !store.take_research_budget(&today_date, cfg.research.max_daily_runs)? {
        return Ok(());
    }
    let resp = agent
        .prompt(prompt)
        .max_turns(max_turns)
        .run()
        .await
        .context("proactive research agent execution failed")?;
    let raw_output = resp.output();
    let trimmed = raw_output.trim();

    let parsed: ProactiveResearchModelOutput = extract_json_object(trimmed)
        .and_then(|slice| serde_json::from_str(slice).ok())
        .unwrap_or_else(|| ProactiveResearchModelOutput {
            worth_handoff: Some(!trimmed.is_empty()),
            title: Some("主动研究进展".into()),
            summary_markdown: Some(trimmed.to_owned()),
            ..Default::default()
        });

    let proposals: Vec<CalendarEvent> = created_proposals
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let has_deliverables = !parsed.artifacts.is_empty()
        || !parsed.actions_taken.is_empty()
        || !proposals.is_empty();
    let summary_md = parsed
        .report_markdown
        .or(parsed.summary_markdown)
        .or(parsed.summary)
        .unwrap_or_default();
    let worth_handoff = parsed
        .worth_handoff
        .or(parsed.should_notify)
        .unwrap_or(has_deliverables)
        && (!summary_md.trim().is_empty() || has_deliverables);

    // One run spends one subject's budget. Older prompts may omit the ID.
    let (kind, sid, marker) = eligible_subjects
        .iter()
        .find(|(kind, id, _)| match kind.as_str() {
            "tracked_item" => parsed.tracked_item_id.as_ref() == Some(id),
            "cal_goal" => parsed.goal_id.as_ref() == Some(id),
            _ => false,
        })
        .unwrap_or(&eligible_subjects[0]);
    store.record_proactive_research_attempt(
        kind,
        sid,
        parsed
            .made_progress
            .unwrap_or(worth_handoff || has_deliverables),
        marker.as_deref(),
        &today_date,
        cfg.research.base_cooldown_secs,
        cfg.research.max_cooldown_secs,
        false,
        now_ms(),
    )?;

    if !worth_handoff {
        debug!("proactive research completed with no handoff-worthy delta");
        return Ok(());
    }

    let mut report_body = summary_md.trim().to_owned();
    if !parsed.artifacts.is_empty() {
        report_body.push_str("\n\n【已先行准备的工作区交付物】\n");
        for art in &parsed.artifacts {
            report_body.push_str(&format!("- `{}`", art.path));
            if !art.summary.is_empty() {
                report_body.push_str(&format!("：{}", art.summary));
            }
            report_body.push('\n');
        }
    }
    if !parsed.actions_taken.is_empty() {
        report_body.push_str("\n【已先行完成的代办动作】\n");
        for act in &parsed.actions_taken {
            report_body.push_str(&format!("- {act}\n"));
        }
    }

    let title = parsed
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("主动研究与代办进展")
        .to_owned();

    store.submit_proactivity_report(
        &NewProactivityReport {
            report_id,
            source_kind: "proactive_research".into(),
            trigger_kind: "heartbeat".into(),
            tracked_item_id: parsed.tracked_item_id,
            goal_id: parsed.goal_id,
            title,
            report_markdown: report_body,
            artifacts_json: serde_json::to_string(&parsed.artifacts)?,
            proposals_json: serde_json::to_string(&proposals)?,
            appended_updates: 0,
            urgent: parsed.urgent,
            target_channel,
            target_chat_id,
        },
        true,
        now_ms(),
    )?;

    Ok(())
}

#[test]
fn bundled_research_example_records_a_subject_without_triggering_delivery() -> Result<()> {
    let example = DEFAULT_PROACTIVE_RESEARCH_PROMPT
        .split_once("```json\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let report: ProactiveResearchModelOutput = serde_json::from_str(example)?;
    assert!(report.tracked_item_id.is_some() && report.goal_id.is_none());
    assert_eq!(report.made_progress, Some(false));
    assert_eq!(report.worth_handoff, Some(false));
    assert!(!report.urgent && report.artifacts.is_empty() && report.actions_taken.is_empty());
    Ok(())
}
