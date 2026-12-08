use anyhow::{Result, ensure};
use reqwest::Method;
use serde_json::{Value, json};

use crate::{
    cal_client::CalTodo,
    inbox_client::{http_status, url_encode},
    store::{ChannelCard, generate_short_card_id, now_ms},
};

use super::{
    CardButton, CardRouter, Channel, OutboundCard, encode_card_callback, format_ms_in_tz,
    render_degraded_card,
};

const TODO_PROPOSAL: &str = "tentative_todo";

impl CardRouter {
    pub(crate) async fn send_tentative_todo_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        todo: &CalTodo,
    ) -> Result<String> {
        ensure!(
            todo.status == "tentative",
            "todo proposal is no longer tentative"
        );
        let lock = self
            .lock_for_card(&format!(
                "{TODO_PROPOSAL}:{}:{chat_id}:{}",
                channel.name(),
                todo.id
            ))
            .await;
        let _guard = lock.lock().await;
        if let Some(card) =
            self.store
                .find_existing_sent_card(channel.name(), chat_id, TODO_PROPOSAL, &todo.id)?
            && card.target_version == todo.version
        {
            return Ok(card.card_id);
        }
        let card_id = generate_short_card_id();
        let due = todo
            .due_at_ms
            .map(|at| format_ms_in_tz(at, &self.timezone))
            .or_else(|| todo.due_date.clone());
        let mut text = format!("📋 {} · 待确认\n清单：{}", todo.title, todo.list_slug);
        if let Some(due) = due {
            text.push_str(&format!("\n到期：{due}"));
        }
        if !todo.notes.is_empty() {
            text.push_str(&format!("\n{}", todo.notes));
        }
        let out = OutboundCard {
            text,
            rows: vec![vec![
                CardButton {
                    label: "✅ 确认".into(),
                    callback_data: encode_card_callback(&card_id, "ok"),
                },
                CardButton {
                    label: "🗑 忽略".into(),
                    callback_data: encode_card_callback(&card_id, "ig"),
                },
            ]],
        };
        let now = now_ms();
        let mut meta = json!({"preview": todo});
        if !channel.capabilities().native_buttons {
            let (_, options) = render_degraded_card(&out);
            meta["quick_replies"] = serde_json::to_value(options)?;
        }
        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().into(),
            chat_id: chat_id.into(),
            message_id: String::new(),
            card_kind: TODO_PROPOSAL.into(),
            target_id: todo.id.clone(),
            target_version: todo.version,
            payload_json: meta.to_string(),
            status: "open".into(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;
        let msg = self
            .dispatch_new_card(channel, chat_id, &out, &mut meta, false)
            .await?;
        self.store.update_card_message_id(&card_id, &msg)?;
        Ok(card_id)
    }

    pub(super) fn is_todo_card(card: &ChannelCard) -> bool {
        card.card_kind == TODO_PROPOSAL
    }

    pub(super) async fn handle_todo_card(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut Value,
        op: &str,
    ) -> Result<(String, bool)> {
        ensure!(
            card.channel == channel.name(),
            "wrong channel for todo card"
        );
        if card.status != "open" {
            return Ok(("这张待办卡片已处理".into(), false));
        }
        let (action, status, card_status, reply) = match op {
            "ok" => ("confirm", "todo", "confirmed", "已确认待办"),
            "ig" => ("dismiss", "dismissed", "dismissed", "已忽略待办"),
            _ => anyhow::bail!("unsupported todo card action"),
        };
        let path = format!("/v1/todos/{}", url_encode(&card.target_id));
        let cal = self.cal.with_write_key(&format!(
            "card:{}:{op}:{}",
            card.card_id, card.target_version
        ));
        let current: CalTodo = cal.call(Method::GET, &path, None, None).await?;
        let preview: CalTodo = serde_json::from_value(meta["preview"].clone())?;
        let mut expected = preview.clone();
        expected.status = status.into();
        expected.version += 1;
        let todo = if current == expected && meta["attempted"] == action {
            current
        } else {
            if current != preview || current.version != card.target_version {
                return Ok(("待办已变更，这张卡片已过期".into(), false));
            }
            meta["attempted"] = json!(action);
            self.store
                .update_channel_card_state(&card.card_id, "open", None, &meta.to_string())?;
            let result: Result<CalTodo> = cal
                .call(
                    Method::POST,
                    &format!("{path}/{action}"),
                    Some(&json!({"version":card.target_version})),
                    None,
                )
                .await;
            match result {
                Ok(todo) => todo,
                Err(err) if http_status(&err).is_some_and(|status| status.as_u16() == 409) => {
                    return Ok(("待办已变更，这张卡片已过期".into(), false));
                }
                Err(err) => return Err(err),
            }
        };
        let sent = self
            .commit_card_edit(
                channel,
                card,
                meta,
                card_status,
                todo.version,
                OutboundCard {
                    text: format!("📋 {reply}：{}", todo.title),
                    rows: Vec::new(),
                },
            )
            .await?;
        Ok((reply.into(), sent))
    }
}
