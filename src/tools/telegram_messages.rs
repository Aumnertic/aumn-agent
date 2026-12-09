use rig_core::tool::{ContextValue, Tool, ToolContext, ToolExecutionError, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::channels::telegram::TEXT_CHAR_LIMIT;

pub(crate) const MAX_TELEGRAM_MESSAGES_PER_TURN: usize = 4;

#[derive(Deserialize, Serialize)]
pub(crate) struct TelegramReplyBudget(pub usize);

impl ContextValue for TelegramReplyBudget {
    const KEY: &'static str = "aumn.telegram_reply_budget";
}

#[derive(Deserialize, Serialize)]
pub(crate) struct QueuedTelegramMessages(pub Vec<String>);

impl ContextValue for QueuedTelegramMessages {
    const KEY: &'static str = "aumn.queued_telegram_messages";
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendTelegramMessagesArgs {
    /// Plain text for each separate Telegram message, in delivery order.
    #[schemars(length(min = 1, max = MAX_TELEGRAM_MESSAGES_PER_TURN))]
    messages: Vec<String>,
}

pub(crate) struct SendTelegramMessagesTool;

impl Tool for SendTelegramMessagesTool {
    const NAME: &'static str = "send_telegram_messages";
    type Args = SendTelegramMessagesArgs;
    type Output = Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        format!(
            "Queue separate Telegram messages for the current chat when the user asks for separate messages \
             or the reply has independent items worth delivering separately. Each entry is delivered in order \
             after this turn completes. Queue up to {MAX_TELEGRAM_MESSAGES_PER_TURN} messages per turn. \
             Each must be nonblank and at most {TEXT_CHAR_LIMIT} characters. Use the final response for an ordinary \
             reply or to add new information after the queued messages. Leave it empty if the queued messages \
             fully answer the user."
        )
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let Some(TelegramReplyBudget(remaining)) =
            context.get().map_err(ToolExecutionError::from_error)?
        else {
            return Err(ToolExecutionError::refused(
                "Separate Telegram messages require a current Telegram chat turn.",
            ));
        };
        let count = args.messages.len();
        if count == 0 || count > remaining {
            return Err(ToolExecutionError::invalid_args(format!(
                "Supply a nonempty messages array. This turn has room for {remaining} more Telegram messages."
            )));
        }
        for (index, message) in args.messages.iter().enumerate() {
            if message.trim().is_empty() || message.chars().nth(TEXT_CHAR_LIMIT).is_some() {
                return Err(ToolExecutionError::invalid_args(format!(
                    "Message {} must contain 1 to {TEXT_CHAR_LIMIT} characters of nonblank text.",
                    index + 1
                )));
            }
        }
        context
            .insert_result(QueuedTelegramMessages(args.messages))
            .map_err(ToolExecutionError::from_error)?;
        Ok(json!({"queued": count, "remaining": remaining - count}))
    }
}
