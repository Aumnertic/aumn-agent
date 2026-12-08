use anyhow::{Context, Result};
use reqwest::Method;
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    AgentToolError, CalendarQuickActArgs, CalendarQuickActTool,
    calendar::{LegacyTodoPosition, TodoWrite},
    parse_flexible_time_ms,
};
use crate::inbox_client::url_encode;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CalArgs {
    #[serde(flatten)]
    pub calendar: CalendarQuickActArgs,
    /// Todo ID for complete_todo, reopen_todo, cancel_todo.
    pub todo_id: Option<String>,
    /// Version from the current Todo, required for Todo transitions.
    pub version: Option<i64>,
    /// YYYY-MM-DD for a date-only Todo, or a datetime for a precise deadline.
    pub due: Option<String>,
    pub notes: Option<String>,
    pub list: Option<String>,
    pub parent_id: Option<String>,
    pub scheduled_event_id: Option<String>,
    /// Status filter for list_todos, such as todo or done.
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
            "list_todos" => {
                let mut params = Vec::new();
                if let Some(status) = &args.status {
                    params.push(format!("status={}", url_encode(status)));
                }
                if let Some(list) = &args.list {
                    params.push(format!("list_slug={}", url_encode(list)));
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
                            due_date,
                            due_at_ms,
                            legacy_external_id: None,
                        },
                        legacy_position.as_deref(),
                    )
                    .await
            }
            op => {
                let (action, expected_status) = match op {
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
                let version = args.version.context("version is required")?;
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
        "Read the local calendar and personal todos. Operations: agenda, list, list_todos. For explicit user requests use create_confirmed, reschedule, update, cancel, restore, add_todo, propose_todo (send a confirmation card), complete_todo, reopen_todo, cancel_todo.".into()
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
