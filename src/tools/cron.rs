use anyhow::{anyhow, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::CronTaskConfig;
use crate::scheduler::cron::validate_and_next_occurrence_ms;
use crate::store::{ScheduledCronTaskRecord, Store, now_ms};

use super::{AgentToolError, InboundToolCall, format_ms_in_tz};

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct CronToolArgs {
    /// Operation: "create" (schedule a recurring cron task), "list" (view scheduled tasks),
    /// "get" (inspect one task), or "cancel" (cancel a scheduled task).
    pub op: String,
    /// Five-field cron expression (`minute hour day-of-month month day-of-week`),
    /// e.g. `"0 18 * * 5"` for every Friday at 18:00. Required for `create`.
    #[serde(default)]
    pub cron: Option<String>,
    /// Instruction executed when the scheduled time arrives. Required for `create`.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Short human-readable title of the scheduled task.
    #[serde(default)]
    pub title: Option<String>,
    /// Optional explicit task ID (1-64 ASCII letters, digits, `-` or `_`). Required for `get` and `cancel`.
    #[serde(default)]
    pub task_id: Option<String>,
    /// Optional IANA timezone override (defaults to the agent's configured timezone).
    #[serde(default)]
    pub timezone: Option<String>,
    /// Optional tracked item ID to bind this scheduled check to; automatically cancelled when the item completes.
    #[serde(default)]
    pub tracked_item_id: Option<String>,
    /// Optional cancellation reason when `op == "cancel"`.
    #[serde(default)]
    pub reason: Option<String>,
    /// Include cancelled tasks when `op == "list"`.
    #[serde(default)]
    pub include_cancelled: bool,
}

#[derive(Clone)]
pub struct CronTool {
    pub store: Store,
    pub default_timezone: String,
    pub static_tasks: Vec<CronTaskConfig>,
    pub origin_channel: Option<String>,
    pub origin_chat_id: Option<String>,
}

fn validate_task_id(id: &str) -> anyhow::Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
        "task_id must contain 1–64 ASCII letters, digits, hyphens or underscores"
    );
    Ok(())
}

impl Tool for CronTool {
    const NAME: &'static str = "cron";
    type Args = CronToolArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        format!(
            "Create, list, inspect, or cancel recurring 5-field cron scheduled tasks in the configured timezone \
             (default `{}`). Due tasks are delivered into `wakeup_events` and report back to the user chat.",
            self.default_timezone
        )
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        self.execute(context, args)
            .await
            .map_err(AgentToolError::from)
    }
}

impl CronTool {
    async fn execute(&self, context: &mut ToolContext, args: CronToolArgs) -> anyhow::Result<Value> {
        let now = now_ms();
        match args.op.trim() {
            "create" | "schedule" => {
                let cron_expr = args
                    .cron
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`cron` expression is required for `create`"))?;
                let prompt = args
                    .prompt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`prompt` is required for `create`"))?;
                let tz = args
                    .timezone
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&self.default_timezone);
                let next_ms = validate_and_next_occurrence_ms(cron_expr, tz, now)?;
                let task_id = match args.task_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(explicit) => {
                        validate_task_id(explicit)?;
                        if self.static_tasks.iter().any(|t| t.id == explicit) {
                            bail!("task_id `{explicit}` conflicts with a static agent.toml cron task");
                        }
                        explicit.to_owned()
                    }
                    None => match InboundToolCall::from_context(context)
                        .map_err(|e| anyhow!(e.0))?
                    {
                        Some(key) => format!(
                            "cron_{:.16}",
                            format!("{:x}", Sha256::digest(key.as_bytes()))
                        ),
                        None => format!("cron_{}", uuid::Uuid::now_v7().simple()),
                    },
                };
                if let Some(item_id) = args
                    .tracked_item_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    ensure!(
                        self.store.is_tracked_item_active(item_id)?,
                        "tracked_item_id `{item_id}` does not exist or is already completed"
                    );
                }
                let title = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        let end = prompt.floor_char_boundary(40);
                        &prompt[..end]
                    })
                    .to_owned();
                let record = ScheduledCronTaskRecord {
                    task_id,
                    title,
                    cron_expr: cron_expr.to_owned(),
                    timezone: tz.to_owned(),
                    prompt: prompt.to_owned(),
                    target_channel: self.origin_channel.clone(),
                    target_chat_id: self.origin_chat_id.clone(),
                    tracked_item_id: args
                        .tracked_item_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    status: "active".into(),
                    cancel_reason: None,
                    created_at_ms: now,
                    updated_at_ms: now,
                };
                let saved = self.store.insert_scheduled_cron_task(&record)?;
                Ok(json!({
                    "task": cron_task_view(&saved, now),
                    "next_scheduled_at_ms": next_ms,
                    "next_scheduled_at_local": next_ms.map(|ms| format_ms_in_tz(ms, &saved.timezone)),
                }))
            }
            "list" => {
                let mut items = Vec::new();
                if args.tracked_item_id.is_none() {
                    for cfg_task in &self.static_tasks {
                        let next_ms =
                            validate_and_next_occurrence_ms(&cfg_task.cron, &cfg_task.timezone, now)
                                .ok()
                                .flatten();
                        items.push(json!({
                            "task_id": cfg_task.id,
                            "title": cfg_task.id,
                            "cron": cfg_task.cron,
                            "timezone": cfg_task.timezone,
                            "prompt": cfg_task.prompt,
                            "source": "config",
                            "status": "active",
                            "next_scheduled_at_ms": next_ms,
                            "next_scheduled_at_local": next_ms.map(|ms| format_ms_in_tz(ms, &cfg_task.timezone)),
                        }));
                    }
                }
                let db_tasks = self.store.list_scheduled_cron_tasks(
                    args.include_cancelled,
                    args.tracked_item_id.as_deref(),
                )?;
                for task in db_tasks {
                    items.push(cron_task_view(&task, now));
                }
                Ok(json!({
                    "count": items.len(),
                    "tasks": items,
                }))
            }
            "get" => {
                let id = args
                    .task_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`task_id` is required for `get`"))?;
                if let Some(cfg_task) = self.static_tasks.iter().find(|t| t.id == id) {
                    let next_ms =
                        validate_and_next_occurrence_ms(&cfg_task.cron, &cfg_task.timezone, now)
                            .ok()
                            .flatten();
                    return Ok(json!({
                        "task": {
                            "task_id": cfg_task.id,
                            "title": cfg_task.id,
                            "cron": cfg_task.cron,
                            "timezone": cfg_task.timezone,
                            "prompt": cfg_task.prompt,
                            "source": "config",
                            "status": "active",
                            "next_scheduled_at_ms": next_ms,
                            "next_scheduled_at_local": next_ms.map(|ms| format_ms_in_tz(ms, &cfg_task.timezone)),
                        }
                    }));
                }
                let task = self
                    .store
                    .get_scheduled_cron_task(id)?
                    .ok_or_else(|| anyhow!("cron task `{id}` not found"))?;
                Ok(json!({ "task": cron_task_view(&task, now) }))
            }
            "cancel" | "delete" => {
                let id = args
                    .task_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("`task_id` is required for `cancel`"))?;
                if self.static_tasks.iter().any(|t| t.id == id) {
                    bail!(
                        "cron task `{id}` is defined in local `agent.toml` (`scheduler.cron_tasks`) and cannot be cancelled dynamically"
                    );
                }
                let updated = self
                    .store
                    .cancel_scheduled_cron_task(id, args.reason.as_deref())?
                    .ok_or_else(|| anyhow!("cron task `{id}` not found"))?;
                Ok(json!({
                    "cancelled": true,
                    "task": cron_task_view(&updated, now),
                }))
            }
            other => bail!("unsupported cron op `{other}`: expected `create`, `list`, `get`, or `cancel`"),
        }
    }
}

fn cron_task_view(task: &ScheduledCronTaskRecord, now: i64) -> Value {
    let next_ms = (task.status == "active")
        .then(|| validate_and_next_occurrence_ms(&task.cron_expr, &task.timezone, now).ok())
        .flatten()
        .flatten();
    json!({
        "task_id": task.task_id,
        "title": task.title,
        "cron": task.cron_expr,
        "timezone": task.timezone,
        "prompt": task.prompt,
        "source": "user",
        "status": task.status,
        "cancel_reason": task.cancel_reason,
        "tracked_item_id": task.tracked_item_id,
        "target_channel": task.target_channel,
        "target_chat_id": task.target_chat_id,
        "next_scheduled_at_ms": next_ms,
        "next_scheduled_at_local": next_ms.map(|ms| format_ms_in_tz(ms, &task.timezone)),
    })
}
