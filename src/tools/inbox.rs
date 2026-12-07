use anyhow::{Context, Result, bail};
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::inbox_client::InboxClient;

use super::{AgentToolError, InboundToolCall};

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct InboxArgs {
    /// Operation: "unread", "list", "search", "context", "detail", "conversations", or "set_policy".
    pub op: String,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub after_id: Option<i64>,
    #[serde(default)]
    pub to_id: Option<i64>,
    #[serde(default)]
    pub around_id: Option<i64>,
    #[serde(default)]
    pub event_id: Option<i64>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub exclude_policy: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone)]
pub struct InboxTool {
    pub inbox: InboxClient,
    pub consumer_id: String,
}

impl Tool for InboxTool {
    const NAME: &'static str = "inbox";
    type Args = InboxArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Query multi-source inbox messages and conversations in aumn-hub. Operations: unread, list, search, context, detail, conversations, set_policy."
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

impl InboxTool {
    async fn run(&self, context: &ToolContext, args: InboxArgs) -> Result<Value> {
        let limit = args.limit.unwrap_or(20).clamp(1, 100);
        match args.op.as_str() {
            "unread" | "list" | "search" => {
                let after = if args.op == "unread" && args.after_id.is_none() {
                    Some(self.inbox.get_cursor(&self.consumer_id).await?.last_event_id)
                } else {
                    args.after_id
                };
                let events = self
                    .inbox
                    .search_inbox(
                        args.query.as_deref(),
                        args.source.as_deref(),
                        args.conversation_id.as_deref(),
                        after,
                        args.to_id,
                        args.exclude_policy.as_deref(),
                        limit,
                    )
                    .await?;
                Ok(json!({ "count": events.len(), "events": events }))
            }
            "context" => {
                let source = args.source.as_deref().context("source is required")?;
                let cid = args
                    .conversation_id
                    .as_deref()
                    .context("conversation_id is required")?;
                let events = self
                    .inbox
                    .inbox_context(source, cid, args.around_id, limit)
                    .await?;
                Ok(json!({ "count": events.len(), "events": events }))
            }
            "detail" => {
                let id = args.event_id.context("event_id is required")?;
                let event = self.inbox.get_inbox_event(id, false).await?;
                Ok(json!({ "event": event }))
            }
            "conversations" => {
                let list = self
                    .inbox
                    .list_conversations(args.source.as_deref(), args.policy.as_deref(), limit)
                    .await?;
                Ok(json!({ "count": list.len(), "conversations": list }))
            }
            "set_policy" => {
                let source = args.source.as_deref().context("source is required")?;
                let cid = args
                    .conversation_id
                    .as_deref()
                    .context("conversation_id is required")?;
                let client = match InboundToolCall::from_context(context)? {
                    Some(key) => self.inbox.with_write_key(&key),
                    None => self.inbox.clone(),
                };
                let updated = client
                    .patch_conversation_policy(
                        source,
                        cid,
                        args.policy.as_deref(),
                        args.alias.as_deref(),
                    )
                    .await?;
                Ok(json!({ "updated_conversation": updated }))
            }
            other => bail!("unsupported inbox op `{other}`"),
        }
    }
}
