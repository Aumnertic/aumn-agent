use anyhow::{Context, Result, ensure};
use reqwest::Method;
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    AgentToolError, CalendarQuickActArgs, CalendarQuickActTool,
    calendar::{LegacyTodoPosition, TodoWrite},
    InboundToolCall, parse_flexible_time_ms,
};
use crate::cal_client::{
    CalMilestone, canonicalize_inferred_fields, canonicalize_repeat_rule,
    validate_todo_difficulty, validate_todo_size,
};
use crate::inbox_client::url_encode;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CalArgs {
    #[serde(flatten)]
    pub calendar: CalendarQuickActArgs,
    /// Todo ID for update_todo, confirm_todo, dismiss_todo, complete_todo, reopen_todo, cancel_todo.
    #[serde(default)]
    pub todo_id: Option<String>,
    /// Goal ID for get_goal, update_goal, complete_goal, pause_goal, reopen_goal, archive_goal, toggle_goal_milestone, or linking a Todo.
    #[serde(default)]
    pub goal_id: Option<String>,
    /// Optional tracked_item_id when linking a Todo in aumn-cal.
    #[serde(default)]
    pub tracked_item_id: Option<String>,
    /// Version from the current Todo or Goal (optional on update_todo/goal ops; required for Todo state transitions).
    #[serde(default)]
    pub version: Option<i64>,
    /// YYYY-MM-DD for a date-only Todo (or Goal `target_date` fallback), or a datetime for a precise Todo deadline (`""` clears due on update_todo).
    #[serde(default)]
    pub due: Option<String>,
    /// Notes for Todos or summary/vision for Goals.
    #[serde(default)]
    pub notes: Option<String>,
    /// Goal summary / success criteria (alias for `notes` on Goal operations).
    #[serde(default)]
    pub summary: Option<String>,
    /// Goal horizon: `"short"` | `"quarter"` | `"semester"` | `"year"` | `"long_term"`.
    #[serde(default)]
    pub horizon: Option<String>,
    /// Goal target date (`YYYY-MM-DD`).
    #[serde(default)]
    pub target_date: Option<String>,
    /// Goal milestones list (`[{id?, title, done?, target_date?}]`) for `add_goal` / `update_goal`.
    #[serde(default)]
    pub milestones: Option<Vec<CalMilestone>>,
    /// Milestone ID for `toggle_goal_milestone`.
    #[serde(default)]
    pub milestone_id: Option<String>,
    /// Explicit Goal progress percentage (`0..=100`) override; omit to auto-compute from milestones, todos, and tracking.
    #[serde(default)]
    pub progress_pct: Option<u8>,
    /// Set `true` on `update_goal` to clear a manual `progress_pct` override back to automatic rollup.
    #[serde(default)]
    pub auto_progress: Option<bool>,
    /// Priority (`0` low .. `3` urgent) for Todos or Goals.
    #[serde(default)]
    pub priority: Option<u8>,
    /// Whether the Todo matters for medium/long-term outcomes. If not explicitly stated by the user, infer from title/notes/context and include `"important"` in `inferred_fields`.
    #[serde(default)]
    pub important: Option<bool>,
    /// Whether the Todo is time-sensitive or has a near/tight deadline. If not explicitly stated by the user, infer from title/notes/context and include `"urgent"` in `inferred_fields`.
    #[serde(default)]
    pub urgent: Option<bool>,
    /// Order-of-magnitude effort scale (not a timer): `"short"` = minutes-scale (分钟级), `"medium"` = hours-scale (小时级), `"long"` = days-scale (天级, multi-day work). If not stated, infer from the task and include `"size"` in `inferred_fields`.
    #[serde(default)]
    pub size: Option<String>,
    /// Cognitive load: `"easy"` (routine/light) or `"hard"` (deep focus/complex). If not stated, infer from the task and include `"difficulty"` in `inferred_fields`.
    #[serde(default)]
    pub difficulty: Option<String>,
    /// Recurrence rule for repeating habits: `"daily"`, `"weekdays"`, `"weekends"`, `"workdays"`, `"offdays"`, or an ISO weekday JSON array like `"[1,3,5]"` (1=Mon..7=Sun). Pass `""` on `update_todo` to clear. If inferred, include `"repeat_rule"` in `inferred_fields`.
    #[serde(default)]
    pub repeat_rule: Option<String>,
    /// Field names from `["important","urgent","size","difficulty","repeat_rule"]` that you inferred from title/description/context rather than being explicitly stated by the user.
    #[serde(default)]
    pub inferred_fields: Option<Vec<String>>,
    /// Optional `YYYY-MM-DD` date for `flow`, `daily_done_todo`, or `daily_skip_todo` (defaults to today).
    #[serde(default)]
    pub date: Option<String>,
    /// Optional status transition reason for Goal operations.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub list: Option<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub scheduled_event_id: Option<String>,
    /// Status filter for list_todos or list_goals.
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Clone)]
pub struct CalTool(pub CalendarQuickActTool);

impl CalTool {
    async fn call_cal(&self, context: &ToolContext, args: &CalArgs) -> Result<Value> {
        let cal = &self.0.cal;
        match args.calendar.op.as_str() {
            "agenda" => {
                let path = match (&args.calendar.start_at, &args.calendar.end_at) {
                    (None, None) => "/v1/agenda?include_todos=1".into(),
                    (Some(from), Some(to)) => format!(
                        "/v1/agenda?include_todos=1&from_ms={}&to_ms={}",
                        parse_flexible_time_ms(from, &self.0.timezone)?,
                        parse_flexible_time_ms(to, &self.0.timezone)?
                    ),
                    _ => anyhow::bail!(
                        "agenda requires both start_at and end_at when using a custom window"
                    ),
                };
                cal.call_json(Method::GET, &path, None).await
            }
            "flow" => {
                let date = match args.date.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => Some(
                        raw.parse::<jiff::civil::Date>()
                            .context("date must be YYYY-MM-DD")?
                            .to_string(),
                    ),
                    None => None,
                };
                cal.flow(date.as_deref()).await
            }
            "list_todos" => {
                let mut params = Vec::new();
                if let Some(status) = &args.status {
                    params.push(format!("status={}", url_encode(status)));
                }
                if let Some(list) = &args.list {
                    params.push(format!("list_slug={}", url_encode(list)));
                }
                if let Some(gid) = &args.goal_id {
                    params.push(format!("goal_id={}", url_encode(gid)));
                }
                if let Some(tid) = &args.tracked_item_id {
                    params.push(format!("tracked_item_id={}", url_encode(tid)));
                }
                let path = if params.is_empty() {
                    "/v1/todos".to_string()
                } else {
                    format!("/v1/todos?{}", params.join("&"))
                };
                cal.call_json(Method::GET, &path, None).await
            }
            op @ ("add_todo" | "propose_todo") => {
                let title = args
                    .calendar
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("title is required")?
                    .to_owned();
                if let Some(p) = args.priority {
                    ensure!(p <= 3, "priority must be 0..=3");
                }
                let size = args
                    .size
                    .as_deref()
                    .map(validate_todo_size)
                    .transpose()?;
                let difficulty = args
                    .difficulty
                    .as_deref()
                    .map(validate_todo_difficulty)
                    .transpose()?;
                let repeat_rule = match args.repeat_rule.as_deref().map(str::trim) {
                    Some("") | None => None,
                    Some(raw) => Some(canonicalize_repeat_rule(raw)?),
                };
                let inferred_fields = match &args.inferred_fields {
                    Some(fields) => {
                        let canon = canonicalize_inferred_fields(fields)?;
                        (!canon.is_empty()).then_some(canon)
                    }
                    None => None,
                };
                let (due_date, due_at_ms) = if let Some(due) = &args.due {
                    if let Ok(date) = due.trim().parse::<jiff::civil::Date>() {
                        (Some(date.to_string()), None)
                    } else {
                        (None, Some(parse_flexible_time_ms(due, &self.0.timezone)?))
                    }
                } else {
                    (None, None)
                };
                let legacy_position = context
                    .get::<LegacyTodoPosition>()?
                    .map(|position| position.0);
                self.0
                    .execute_todo_intent(
                        TodoWrite::Create {
                            proposal: op == "propose_todo",
                            title,
                            notes: args.notes.as_deref().unwrap_or_default().to_owned(),
                            list_slug: args.list.as_deref().unwrap_or("inbox").to_owned(),
                            parent_id: args.parent_id.clone(),
                            scheduled_event_id: args.scheduled_event_id.clone(),
                            goal_id: args.goal_id.clone(),
                            tracked_item_id: args.tracked_item_id.clone(),
                            priority: args.priority,
                            important: args.important,
                            urgent: args.urgent,
                            size,
                            difficulty,
                            repeat_rule,
                            inferred_fields,
                            due_date,
                            due_at_ms,
                            legacy_external_id: None,
                        },
                        legacy_position.as_deref(),
                    )
                    .await
            }
            "update_todo" | "edit_todo" => {
                let todo_id = args
                    .todo_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("todo_id is required for update_todo")?
                    .to_owned();
                if let Some(p) = args.priority {
                    ensure!(p <= 3, "priority must be 0..=3");
                }
                let version = match args.version {
                    Some(v) => v,
                    None => cal.get_todo(&todo_id).await?.version,
                };
                let mut patch = serde_json::Map::new();
                if let Some(title) = args
                    .calendar
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    patch.insert("title".into(), json!(title));
                }
                if let Some(notes) = &args.notes {
                    patch.insert("notes".into(), json!(notes));
                }
                if let Some(list) = &args.list {
                    patch.insert("list_slug".into(), json!(list));
                }
                if let Some(parent_id) = &args.parent_id {
                    let v = parent_id.trim();
                    patch.insert(
                        "parent_id".into(),
                        if v.is_empty() { Value::Null } else { json!(v) },
                    );
                }
                if let Some(ev_id) = &args.scheduled_event_id {
                    let v = ev_id.trim();
                    patch.insert(
                        "scheduled_event_id".into(),
                        if v.is_empty() { Value::Null } else { json!(v) },
                    );
                }
                if let Some(gid) = &args.goal_id {
                    let v = gid.trim();
                    patch.insert(
                        "goal_id".into(),
                        if v.is_empty() { Value::Null } else { json!(v) },
                    );
                }
                if let Some(tid) = &args.tracked_item_id {
                    let v = tid.trim();
                    patch.insert(
                        "tracked_item_id".into(),
                        if v.is_empty() { Value::Null } else { json!(v) },
                    );
                }
                if let Some(p) = args.priority {
                    patch.insert("priority".into(), json!(p));
                }
                if let Some(important) = args.important {
                    patch.insert("important".into(), json!(important));
                }
                if let Some(urgent) = args.urgent {
                    patch.insert("urgent".into(), json!(urgent));
                }
                if let Some(size) = &args.size {
                    patch.insert("size".into(), json!(validate_todo_size(size)?));
                }
                if let Some(difficulty) = &args.difficulty {
                    patch.insert(
                        "difficulty".into(),
                        json!(validate_todo_difficulty(difficulty)?),
                    );
                }
                if let Some(repeat_rule) = &args.repeat_rule {
                    let raw = repeat_rule.trim();
                    if raw.is_empty() {
                        patch.insert("repeat_rule".into(), Value::Null);
                    } else {
                        patch.insert("repeat_rule".into(), json!(canonicalize_repeat_rule(raw)?));
                    }
                }
                if let Some(inferred) = &args.inferred_fields {
                    patch.insert(
                        "inferred_fields".into(),
                        json!(canonicalize_inferred_fields(inferred)?),
                    );
                }
                if let Some(due) = &args.due {
                    let raw = due.trim();
                    if raw.is_empty() {
                        patch.insert("due_date".into(), Value::Null);
                        patch.insert("due_at_ms".into(), Value::Null);
                    } else if let Ok(date) = raw.parse::<jiff::civil::Date>() {
                        patch.insert("due_date".into(), json!(date.to_string()));
                        patch.insert("due_at_ms".into(), Value::Null);
                    } else {
                        let ms = parse_flexible_time_ms(raw, &self.0.timezone)?;
                        patch.insert("due_date".into(), Value::Null);
                        patch.insert("due_at_ms".into(), json!(ms));
                    }
                }
                ensure!(
                    !patch.is_empty(),
                    "update_todo requires at least one field to update"
                );
                self.0
                    .execute_todo_intent(
                        TodoWrite::Patch {
                            todo_id,
                            version,
                            patch: Value::Object(patch),
                        },
                        None,
                    )
                    .await
            }
            "list_goals" => {
                cal.list_goals(
                    args.status.as_deref(),
                    args.horizon.as_deref(),
                    args.calendar.category.as_deref(),
                )
                .await
            }
            "get_goal" => {
                let gid = args
                    .goal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("goal_id is required for get_goal")?;
                cal.get_goal(gid).await
            }
            "add_goal" => {
                let title = args
                    .calendar
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("title is required for add_goal")?;
                let mut body = json!({
                    "title": title,
                    "summary": args.summary.as_deref().or(args.notes.as_deref()).unwrap_or_default(),
                    "category": args.calendar.category.as_deref().unwrap_or("general"),
                    "horizon": args.horizon.as_deref().unwrap_or("quarter"),
                });
                if let Some(gid) = args.goal_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    body["id"] = json!(gid);
                }
                if let Some(td) = args
                    .target_date
                    .as_deref()
                    .or(args.due.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    body["target_date"] = json!(td);
                }
                if let Some(ms) = &args.milestones {
                    body["milestones"] = serde_json::to_value(ms)?;
                }
                if let Some(pct) = args.progress_pct {
                    body["progress_pct"] = json!(pct);
                }
                if let Some(p) = args.priority {
                    body["priority"] = json!(p);
                }
                let keyed = match InboundToolCall::from_context(context)
                    .map_err(|e| anyhow::anyhow!(e.0))?
                {
                    Some(k) => cal.with_write_key(&k),
                    None => cal.clone(),
                };
                let goal = keyed.add_goal(&body).await?;
                Ok(serde_json::to_value(goal)?)
            }
            "update_goal" | "edit_goal" => {
                let gid = args
                    .goal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("goal_id is required for update_goal")?;
                let mut patch = serde_json::Map::new();
                if let Some(title) = args
                    .calendar
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    patch.insert("title".into(), json!(title));
                }
                if let Some(sum) = args.summary.as_ref().or(args.notes.as_ref()) {
                    patch.insert("summary".into(), json!(sum));
                }
                if let Some(cat) = &args.calendar.category {
                    patch.insert("category".into(), json!(cat));
                }
                if let Some(h) = &args.horizon {
                    patch.insert("horizon".into(), json!(h));
                }
                if let Some(td) = args.target_date.as_ref().or(args.due.as_ref()) {
                    let v = td.trim();
                    patch.insert(
                        "target_date".into(),
                        if v.is_empty() { Value::Null } else { json!(v) },
                    );
                }
                if let Some(ms) = &args.milestones {
                    patch.insert("milestones".into(), serde_json::to_value(ms)?);
                }
                if args.auto_progress == Some(true) {
                    patch.insert("progress_pct".into(), Value::Null);
                } else if let Some(pct) = args.progress_pct {
                    patch.insert("progress_pct".into(), json!(pct));
                }
                if let Some(p) = args.priority {
                    patch.insert("priority".into(), json!(p));
                }
                ensure!(
                    !patch.is_empty(),
                    "update_goal requires at least one field to update"
                );
                let goal = cal
                    .patch_goal(gid, Value::Object(patch), args.version)
                    .await?;
                Ok(serde_json::to_value(goal)?)
            }
            op @ ("complete_goal"
            | "pause_goal"
            | "reopen_goal"
            | "archive_goal"
            | "toggle_goal_milestone") => {
                let gid = args
                    .goal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("goal_id is required")?;
                let action = match op {
                    "complete_goal" => "complete",
                    "pause_goal" => "pause",
                    "reopen_goal" => "reopen",
                    "archive_goal" => "archive",
                    "toggle_goal_milestone" => "toggle_milestone",
                    _ => unreachable!(),
                };
                if action == "toggle_milestone" {
                    ensure!(
                        args.milestone_id
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty()),
                        "milestone_id is required for toggle_goal_milestone"
                    );
                }
                let goal = cal
                    .transition_goal(
                        gid,
                        action,
                        args.version,
                        args.reason.as_deref(),
                        args.milestone_id.as_deref(),
                    )
                    .await?;
                Ok(serde_json::to_value(goal)?)
            }
            op @ ("daily_done_todo" | "daily_done" | "daily_skip_todo" | "daily_skip") => {
                let todo_id = args
                    .todo_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("todo_id is required")?;
                let date = match args.date.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => Some(
                        raw.parse::<jiff::civil::Date>()
                            .context("date must be YYYY-MM-DD")?
                            .to_string(),
                    ),
                    None => None,
                };
                let keyed = match InboundToolCall::from_context(context)
                    .map_err(|e| anyhow::anyhow!(e.0))?
                {
                    Some(k) => cal.with_write_key(&k),
                    None => cal.clone(),
                };
                let todo = if matches!(op, "daily_done_todo" | "daily_done") {
                    keyed
                        .daily_done_todo(todo_id, args.version, true, date.as_deref())
                        .await?
                } else {
                    keyed
                        .daily_skip_todo(todo_id, args.version, true, date.as_deref())
                        .await?
                };
                Ok(serde_json::to_value(todo)?)
            }
            op => {
                let (action, expected_status) = match op {
                    "confirm_todo" => ("confirm", "todo"),
                    "dismiss_todo" => ("dismiss", "dismissed"),
                    "complete_todo" => ("complete", "done"),
                    "reopen_todo" => ("reopen", "todo"),
                    "cancel_todo" => ("cancel", "cancelled"),
                    _ => anyhow::bail!("unknown cal operation {op}"),
                };
                let todo_id = args
                    .todo_id
                    .as_deref()
                    .context("todo_id is required")?
                    .to_owned();
                let version = match args.version {
                    Some(v) => v,
                    None => cal.get_todo(&todo_id).await?.version,
                };
                self.0
                    .execute_todo_intent(
                        TodoWrite::Transition {
                            todo_id,
                            action: action.to_owned(),
                            expected_status: expected_status.to_owned(),
                            version,
                        },
                        None,
                    )
                    .await
            }
        }
    }
}

impl Tool for CalTool {
    const NAME: &'static str = "cal";
    type Args = CalArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Read and manage the local calendar, personal todos, execution flow, and long-horizon goals in aumn-cal. \
         Read ops: agenda, flow, list, list_todos, list_goals, get_goal. \
         Event ops: create_confirmed, reschedule, update, cancel, restore. \
         Todo ops: add_todo, propose_todo (sends confirmation card), update_todo, confirm_todo, dismiss_todo, complete_todo, reopen_todo, cancel_todo, daily_done_todo, daily_skip_todo (supports subtasks via parent_id, priority 0..3, list, goal_id, tracked_item_id, 4D attributes important/urgent/size/difficulty, repeat_rule, and inferred_fields). \
         When creating, proposing, or triaging a todo whose attributes (important, urgent, size, difficulty, repeat_rule) were not explicitly stated by the user, infer sensible values from the task title, notes, and context rather than leaving them unset, and record every model-inferred field name in inferred_fields; existing todos missing attributes can also be backfilled via update_todo. \
         Goal ops: add_goal, update_goal, complete_goal, pause_goal, reopen_goal, archive_goal, toggle_goal_milestone.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Value, AgentToolError> {
        if matches!(
            args.calendar.op.as_str(),
            "list" | "create_confirmed" | "reschedule" | "update" | "cancel" | "restore"
        ) {
            return self.0.call(context, args.calendar).await;
        }
        self.call_cal(context, &args).await.map_err(Into::into)
    }
}
