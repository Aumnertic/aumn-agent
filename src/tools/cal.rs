use anyhow::{Context, Result, ensure};
use reqwest::Method;
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    AgentToolError, CalendarQuickActArgs, CalendarQuickActTool, InboundToolCall,
    parse_flexible_time_ms,
};
use crate::{
    cal_client::CalTodo,
    inbox_client::{http_status, url_encode},
};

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
                    .context("title is required")?;
                let mut body = json!({
                    "title": title,
                    "notes": args.notes.as_deref().unwrap_or_default(),
                    "list_slug": args.list.as_deref().unwrap_or("inbox"),
                    "parent_id": args.parent_id,
                    "scheduled_event_id": args.scheduled_event_id,
                });
                if let Some(due) = &args.due {
                    if let Ok(date) = due.parse::<jiff::civil::Date>() {
                        body["due_date"] = json!(date.to_string());
                    } else {
                        body["due_at_ms"] = json!(parse_flexible_time_ms(due, &self.0.timezone)?);
                    }
                }
                let inbound_key = InboundToolCall::from_context(context)
                    .map_err(|e| anyhow::anyhow!(e))?;
                if let (Some((store, _, _)), Some(op_key)) = (&self.0.inbound, &inbound_key)
                    && let Some(done) = store.tool_result::<Value>(op_key)?
                {
                    return Ok(done);
                }
                let key = inbound_key
                    .clone()
                    .unwrap_or_else(|| format!("cal:todo:{}", uuid::Uuid::new_v4()));
                body["external_id"] = json!(key);
                let keyed = cal.with_write_key(&key);
                if op == "propose_todo" {
                    let chat = self
                        .0
                        .origin_chat_id
                        .as_deref()
                        .context("todo confirmation requires a chat")?;
                    let todo: CalTodo = keyed.propose_todo(&body).await?;
                    if todo.status == "tentative"
                        && let (Some((store, _, _)), Some(op_key)) = (&self.0.inbound, &inbound_key)
                    {
                        store.set_kv(
                            &format!("pending_todo_card:{op_key}"),
                            &serde_json::to_string(&json!({"chat_id": chat, "todo": &todo}))?,
                        )?;
                    }
                    let card = if todo.status == "tentative" {
                        Some(
                            self.0
                                .card_router
                                .send_tentative_todo_card(self.0.channel.as_ref(), chat, &todo)
                                .await?,
                        )
                    } else {
                        None
                    };
                    let out = json!({"todo":todo,"confirmation_card_id":card});
                    if let (Some((store, _, _)), Some(op_key)) = (&self.0.inbound, &inbound_key) {
                        store.save_tool_result(op_key, &out)?;
                        let _ = store.delete_kv(&format!("pending_todo_card:{op_key}"));
                    }
                    Ok(out)
                } else {
                    let todo: CalTodo = keyed.add_todo(&body).await?;
                    let out = serde_json::to_value(todo)?;
                    if let (Some((store, _, _)), Some(op_key)) = (&self.0.inbound, &inbound_key) {
                        store.save_tool_result(op_key, &out)?;
                    }
                    Ok(out)
                }
            }
            op => {
                let (action, status) = match op {
                    "complete_todo" => ("complete", "done"),
                    "reopen_todo" => ("reopen", "todo"),
                    "cancel_todo" => ("cancel", "cancelled"),
                    _ => anyhow::bail!("unknown cal operation {op}"),
                };
                let id = args.todo_id.as_deref().context("todo_id is required")?;
                let version = args.version.context("version is required")?;
                let path = format!("/v1/todos/{}", url_encode(id));
                let key = InboundToolCall::from_context(context).map_err(|e| anyhow::anyhow!(e))?;
                let client = match key.as_deref() {
                    Some(k) => cal.with_write_key(k),
                    None => cal.clone(),
                };
                let result = client
                    .call_json(
                        Method::POST,
                        &format!("{path}/{action}"),
                        Some(&json!({"version":version})),
                    )
                    .await;
                match result {
                    Err(error)
                        if http_status(&error).is_some_and(|status| status.as_u16() == 409) =>
                    {
                        let current: Value = cal.call_json(Method::GET, &path, None).await?;
                        ensure!(
                            version.checked_add(1) == current["version"].as_i64()
                                && current["status"] == status,
                            "{error}"
                        );
                        Ok(current)
                    }
                    result => result,
                }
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
