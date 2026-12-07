use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hooks::HookRunner;
use crate::skills::is_valid_slug;
use crate::store::{HookUpsert, Store, now_ms};

use super::{AgentToolError, InboundToolCall};

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ManageHooksArgs {
    /// Operation: "list", "get", "upsert", "enable", "disable", "remove", or "test_run".
    pub op: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Bash probe script that sources `$AUMN_HOOK_RUNTIME` and exits with `wake` or `silent`.
    #[serde(default)]
    pub script: Option<String>,
    #[serde(default)]
    pub poll_interval_secs: Option<i64>,
    #[serde(default)]
    pub wake_prompt: Option<String>,
    /// "urgent" or "routine" (default "routine").
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub debounce_ms: Option<i64>,
    /// "readonly" or "propose" (default "readonly").
    #[serde(default)]
    pub worker_profile: Option<String>,
    #[serde(default)]
    pub ttl_minutes: Option<i64>,
    #[serde(default)]
    pub include_disabled: Option<bool>,
}

#[derive(Clone)]
pub struct ManageHooksTool {
    pub store: Store,
    pub runner: Arc<HookRunner>,
}

impl Tool for ManageHooksTool {
    const NAME: &'static str = "manage_hooks";
    type Args = ManageHooksArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Manage self-authored Bash monitor hooks ($AUMN_HOOK_RUNTIME with wake/silent). Operations: list, get, upsert, enable, disable, remove, test_run."
            .into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let out = self.run(context, args).await?;
        Ok(out)
    }
}

impl ManageHooksTool {
    async fn run(&self, context: &ToolContext, args: ManageHooksArgs) -> Result<Value> {
        let op_key = InboundToolCall::from_context(context)?;
        match args.op.as_str() {
            "list" => {
                let hooks = self
                    .store
                    .list_hooks(args.include_disabled.unwrap_or(true))?;
                Ok(json!({ "count": hooks.len(), "hooks": hooks }))
            }
            "get" => {
                let name = args.name.as_deref().context("name is required")?;
                let hook = self.store.get_hook(name)?;
                let runs = self.store.list_hook_runs(Some(name), 10)?;
                Ok(json!({ "hook": hook, "recent_runs": runs }))
            }
            "upsert" => {
                let name = args.name.as_deref().context("name is required")?;
                ensure!(is_valid_slug(name), "invalid hook slug `{name}`");
                let script = args.script.as_deref().context("script is required")?;
                HookRunner::validate_bash_syntax(script).await?;
                let poll = args.poll_interval_secs.unwrap_or(60);
                ensure!(poll >= 1, "poll_interval_secs must be >= 1");
                let wake_prompt = args
                    .wake_prompt
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .context("wake_prompt is required")?;
                let priority = args.priority.as_deref().unwrap_or("routine");
                ensure!(
                    matches!(priority, "urgent" | "routine"),
                    "priority must be `urgent` or `routine`"
                );
                let worker_profile = args.worker_profile.as_deref().unwrap_or("readonly");
                ensure!(
                    matches!(worker_profile, "readonly" | "propose"),
                    "worker_profile must be `readonly` or `propose`"
                );
                let expires_at_ms = args
                    .ttl_minutes
                    .map(|m| now_ms().saturating_add(m.max(1).saturating_mul(60_000)));
                let hook = self.store.upsert_hook_once(
                    op_key.as_deref(),
                    &HookUpsert {
                        name: name.to_string(),
                        description: args.description.unwrap_or_default(),
                        script: script.to_string(),
                        poll_interval_secs: poll,
                        wake_prompt: wake_prompt.to_string(),
                        priority: priority.to_string(),
                        debounce_ms: args.debounce_ms.unwrap_or(0).max(0),
                        worker_profile: worker_profile.to_string(),
                        expires_at_ms,
                        max_consecutive_failures: 3,
                    },
                )?;
                Ok(json!({ "hook": hook }))
            }
            "enable" | "disable" => {
                let name = args.name.as_deref().context("name is required")?;
                let enabled = args.op == "enable";
                let hook = self
                    .store
                    .set_hook_enabled_once(op_key.as_deref(), name, enabled)?
                    .with_context(|| format!("hook `{name}` not found"))?;
                Ok(json!({ "hook": hook }))
            }
            "remove" => {
                let name = args.name.as_deref().context("name is required")?;
                let removed = self.store.remove_hook_once(op_key.as_deref(), name)?;
                Ok(json!({ "name": name, "removed": removed }))
            }
            "test_run" => {
                let name = args.name.as_deref().context("name is required")?;
                let result = self.runner.run_hook_once(name, false).await?;
                Ok(serde_json::to_value(result)?)
            }
            other => bail!("unsupported manage_hooks op `{other}`"),
        }
    }
}
