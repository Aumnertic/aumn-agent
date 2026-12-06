pub mod onebot;
pub mod telegram;

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::hub_client::{CalendarEvent, HubClient, PatchCalendarRequest};
use crate::mailbox::{ConflictUpdateItem, MailboxSender, MainEvent};
use crate::main_agent::StoredChatReply;
use crate::store::{ChannelCard, Store, generate_short_card_id, now_ms};
use crate::tools::format_ms_in_tz;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardButton {
    pub label: String,
    /// Must stay <= 64B for Telegram; our short protocol `c:<10char>:<2char>` is 15 bytes!
    pub callback_data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundCard {
    pub text: String,
    pub rows: Vec<Vec<CardButton>>,
}

#[async_trait]
pub trait Channel: Send + Sync {
    fn name(&self) -> &'static str;
    fn is_enabled(&self) -> bool {
        true
    }
    fn default_chat_id(&self) -> Option<String>;
    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String>;
    async fn send_outbox_text(&self, chat_id: &str, text: &str, _delivery_id: &str) -> Result<()> {
        self.send_text(chat_id, text).await?;
        Ok(())
    }
    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String>;
    async fn edit_card(&self, chat_id: &str, message_id: &str, card: &OutboundCard) -> Result<()>;
    async fn run_inbound_loop(
        self: Arc<Self>,
        mailbox_tx: MailboxSender,
        card_router: Arc<CardRouter>,
        shutdown: CancellationToken,
    ) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCallback {
    pub card_id: String,
    pub op: String,
}

pub fn parse_card_callback(data: &str) -> Option<ParsedCallback> {
    let mut parts = data.split(':');
    let prefix = parts.next()?;
    if prefix != "c" {
        return None;
    }
    let card_id = parts.next()?.trim();
    let op = parts.next()?.trim();
    if card_id.is_empty() || op.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(ParsedCallback {
        card_id: card_id.to_string(),
        op: op.to_string(),
    })
}

pub fn encode_card_callback(card_id: &str, op: &str) -> String {
    let encoded = format!("c:{card_id}:{op}");
    debug_assert!(
        encoded.len() <= 16,
        "callback_data `{encoded}` exceeded 16-byte compact budget"
    );
    encoded
}

/// 0-Token interactive card router (`DESIGN.md §4.3`):
/// Serializes callbacks per `card_id` and executes `[✅ 确认] [🕒 改期] [🗑 忽略] [↩️ 撤回]` directly against `aumn-hub`.
pub struct CardRouter {
    store: Store,
    hub: HubClient,
    timezone: String,
    card_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl CardRouter {
    pub fn new(store: Store, hub: HubClient, timezone: impl Into<String>) -> Self {
        Self {
            store,
            hub,
            timezone: timezone.into(),
            card_locks: Mutex::new(HashMap::new()),
        }
    }

    async fn lock_for_card(&self, card_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.card_locks.lock().await;
        map.entry(card_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub async fn send_tentative_proposal_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        event: &CalendarEvent,
    ) -> Result<String> {
        if let Some(existing) = self.store.find_existing_sent_card(
            channel.name(),
            chat_id,
            "tentative_proposal",
            &event.id,
        )? {
            return Ok(existing.card_id);
        }

        let card_id = generate_short_card_id();
        let text = render_calendar_card_text(event, &self.timezone, "待确认提案 (tentative)");
        let outbound = OutboundCard {
            text: text.clone(),
            rows: vec![vec![
                CardButton {
                    label: "✅ 确认".to_string(),
                    callback_data: encode_card_callback(&card_id, "ok"),
                },
                CardButton {
                    label: "🕒 改期".to_string(),
                    callback_data: encode_card_callback(&card_id, "rs"),
                },
                CardButton {
                    label: "🗑 忽略".to_string(),
                    callback_data: encode_card_callback(&card_id, "ig"),
                },
            ]],
        };

        let now = now_ms();
        let payload_json = serde_json::to_string(&serde_json::json!({
            "title": event.title,
            "description": event.description,
            "location": event.location,
            "start_at_ms": event.start_at_ms,
            "end_at_ms": event.end_at_ms,
            "source": event.source,
            "source_inbox_id": event.source_inbox_id,
            "base_text": text,
        }))?;

        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "tentative_proposal".to_string(),
            target_id: event.id.clone(),
            target_version: event.version,
            payload_json,
            status: "open".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;

        let msg_id = channel.send_card(chat_id, &outbound).await?;
        self.store.update_card_message_id(&card_id, &msg_id)?;
        Ok(card_id)
    }

    pub async fn send_conflict_update_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        dedup_key: &str,
        conflict: &ConflictUpdateItem,
    ) -> Result<String> {
        if let Some(existing) = self.store.find_existing_sent_conflict_card(
            channel.name(),
            chat_id,
            &conflict.existing_event_id,
            dedup_key,
        )? {
            return Ok(existing.card_id);
        }

        let current = self
            .hub
            .get_calendar_event(&conflict.existing_event_id)
            .await?;
        let card_id = generate_short_card_id();
        // An older outbox can contain a partial interval that became invalid
        // against the event. Keep the clue visible with no confirmation action.
        let (patch, invalid_interval) = match build_conflict_patch(
            conflict,
            &current,
            &self.timezone,
        ) {
            Ok(patch) => (patch, false),
            Err(err) => {
                tracing::warn!(event_id = %current.id, %err, "invalid conflict interval at delivery");
                (None, true)
            }
        };
        let mut outbound =
            conflict_card(&card_id, conflict, &current, patch.as_ref(), &self.timezone);
        if invalid_interval {
            outbound
                .text
                .push_str("\n提议的时间与当前日程不符，请核对起止时间。");
        }
        let now = now_ms();
        let payload_json = serde_json::to_string(&serde_json::json!({
            "dedup_key": dedup_key,
            "title": current.title,
            "conflict": conflict,
            "patch": patch,
            "base_text": outbound.text,
        }))?;

        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "conflict_update".to_string(),
            target_id: conflict.existing_event_id.clone(),
            target_version: current.version,
            payload_json,
            status: "open".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;

        let msg_id = channel.send_card(chat_id, &outbound).await?;
        self.store.update_card_message_id(&card_id, &msg_id)?;
        Ok(card_id)
    }

    pub async fn send_confirmed_undo_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        event: &CalendarEvent,
    ) -> Result<String> {
        if let Some(id) = self.store.sent_undo_card(
            channel.name(),
            chat_id,
            "confirmed_direct",
            &event.id,
            event.version,
        )? {
            return Ok(id);
        }
        let card_id = generate_short_card_id();
        let text = render_calendar_card_text(event, &self.timezone, "已写入日历 ✅");
        let outbound = OutboundCard {
            text: text.clone(),
            rows: vec![vec![CardButton {
                label: "↩️ 撤回".to_string(),
                callback_data: encode_card_callback(&card_id, "un"),
            }]],
        };

        let now = now_ms();
        let payload_json = serde_json::to_string(&serde_json::json!({
            "issued_version": event.version,
            "title": event.title,
            "start_at_ms": event.start_at_ms,
            "end_at_ms": event.end_at_ms,
            "base_text": text,
        }))?;

        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "confirmed_direct".to_string(),
            target_id: event.id.clone(),
            target_version: event.version,
            payload_json,
            status: "confirmed".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;

        let msg_id = channel.send_card(chat_id, &outbound).await?;
        self.store.update_card_message_id(&card_id, &msg_id)?;
        Ok(card_id)
    }

    pub async fn send_rescheduled_undo_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        event: &CalendarEvent,
    ) -> Result<String> {
        if let Some(id) = self.store.sent_undo_card(
            channel.name(),
            chat_id,
            "rescheduled_direct",
            &event.id,
            event.version,
        )? {
            return Ok(id);
        }
        let card_id = generate_short_card_id();
        let text = render_calendar_card_text(event, &self.timezone, "已改期更新 ✅");
        let outbound = OutboundCard {
            text: text.clone(),
            rows: vec![vec![CardButton {
                label: "↩️ 撤回".to_string(),
                callback_data: encode_card_callback(&card_id, "un"),
            }]],
        };

        let now = now_ms();
        let payload_json = serde_json::to_string(&serde_json::json!({
            "issued_version": event.version,
            "title": event.title,
            "start_at_ms": event.start_at_ms,
            "end_at_ms": event.end_at_ms,
            "base_text": text,
        }))?;

        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "rescheduled_direct".to_string(),
            target_id: event.id.clone(),
            target_version: event.version,
            payload_json,
            status: "confirmed".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;

        let msg_id = channel.send_card(chat_id, &outbound).await?;
        self.store.update_card_message_id(&card_id, &msg_id)?;
        Ok(card_id)
    }

    async fn deliver_pending_edit(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut serde_json::Value,
    ) -> Result<()> {
        let Some(pending) = meta.get("pending_edit") else {
            return Ok(());
        };
        let edit = serde_json::from_value::<OutboundCard>(pending.clone())?;
        channel
            .edit_card(&card.chat_id, &card.message_id, &edit)
            .await?;
        meta.as_object_mut().unwrap().remove("pending_edit");
        meta["displayed_status"] = serde_json::json!(card.status);
        self.store.update_channel_card_state(
            &card.card_id,
            &card.status,
            Some(card.target_version),
            &serde_json::to_string(meta)?,
        )
    }

    async fn commit_card_edit(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut serde_json::Value,
        status: &str,
        version: i64,
        edit: OutboundCard,
    ) -> Result<()> {
        meta["pending_edit"] = serde_json::to_value(edit)?;
        self.store.update_channel_card_state(
            &card.card_id,
            status,
            Some(version),
            &serde_json::to_string(meta)?,
        )?;
        let updated = ChannelCard {
            status: status.into(),
            target_version: version,
            ..card.clone()
        };
        self.deliver_pending_edit(channel, &updated, meta).await
    }

    async fn confirm_card(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut serde_json::Value,
    ) -> Result<String> {
        if card.status == "confirmed" {
            // Pre-upgrade confirmations persisted status before editing Telegram.
            // A queued tap on the old UI repairs it without sending another Hub write.
            if meta["displayed_status"] != "confirmed"
                && matches!(
                    card.card_kind.as_str(),
                    "tentative_proposal" | "conflict_update"
                )
            {
                let event = self.hub.get_calendar_event(&card.target_id).await?;
                if event.version != card.target_version {
                    return Ok("日程已变更，这张卡片已过期".into());
                }
                self.publish_confirmation(channel, card, meta, &event)
                    .await?;
            }
            return Ok("这张卡片已确认处理".into());
        }
        if card.status != "open" {
            return Ok("这张卡片已失效".into());
        }
        let hub = self
            .hub
            .with_write_key(&format!("card:{}:ok:{}", card.card_id, card.target_version));
        let current = hub.get_calendar_event(&card.target_id).await?;
        let conflict = card.card_kind == "conflict_update";
        let patch = if conflict {
            let Some(stored) = meta.get("patch") else {
                if current.version != card.target_version || current.status != "confirmed" {
                    return Ok("日程已变更，这张卡片已过期".into());
                }
                // A queued click on a legacy prose-only card must not authorize a new preview.
                let change = serde_json::from_value(meta["conflict"].clone())?;
                self.send_conflict_update_card(
                    channel,
                    &card.chat_id,
                    &format!("reissue:{}", card.card_id),
                    &change,
                )
                .await?;
                let edit = OutboundCard {
                    text: format!("「{}」的变更已重新发卡，请核对新卡。", current.title),
                    rows: vec![],
                };
                self.commit_card_edit(channel, card, meta, "superseded", card.target_version, edit)
                    .await?;
                return Ok("请核对新卡上的变更".into());
            };
            let Some(patch) =
                serde_json::from_value::<Option<PatchCalendarRequest>>(stored.clone())?
            else {
                return Ok("没有可确认的日程变更".into());
            };
            patch
        } else {
            PatchCalendarRequest {
                status: Some("confirmed".into()),
                version: Some(card.target_version),
                ..Default::default()
            }
        };
        let before: CalendarEvent = match meta.get("confirm_before") {
            Some(value) => serde_json::from_value(value.clone())?,
            None => {
                let required = if conflict { "confirmed" } else { "tentative" };
                if current.version != card.target_version || current.status != required {
                    return Ok("日程已变更，这张卡片已过期".into());
                }
                // Write-ahead snapshot preserves the inverse even if Hub applies the
                // mutation and its response (or the daemon) disappears.
                meta["confirm_before"] = serde_json::to_value(&current)?;
                self.store.update_channel_card_state(
                    &card.card_id,
                    "open",
                    None,
                    &serde_json::to_string(meta)?,
                )?;
                current.clone()
            }
        };
        let updated = if patch.produced(&before, &current) {
            current
        } else {
            if current.version != card.target_version {
                self.store
                    .update_channel_card_status(&card.card_id, "superseded", None)?;
                return Ok("日程已变更，这张卡片已过期".into());
            }
            let result = if conflict {
                hub.patch_calendar_event(&card.target_id, &patch).await
            } else {
                hub.confirm_calendar_event(&card.target_id, Some(card.target_version))
                    .await
            };
            match result {
                Ok(event) => event,
                Err(err)
                    if crate::hub_client::hub_status(&err)
                        .is_some_and(|s| matches!(s.as_u16(), 409 | 412)) =>
                {
                    self.store
                        .update_channel_card_status(&card.card_id, "superseded", None)?;
                    return Ok("日程已变更，这张卡片已过期".into());
                }
                Err(err) => return Err(err),
            }
        };
        if conflict {
            meta["undo_patch"] = serde_json::to_value(PatchCalendarRequest {
                title: patch.title.as_ref().map(|_| before.title),
                location: patch.location.as_ref().map(|_| before.location),
                start_at_ms: patch.start_at_ms.map(|_| before.start_at_ms),
                end_at_ms: patch.end_at_ms.map(|_| before.end_at_ms),
                status: patch.status.as_ref().map(|_| before.status),
                ..Default::default()
            })?;
        }
        meta.as_object_mut().unwrap().remove("confirm_before");
        self.publish_confirmation(channel, card, meta, &updated)
            .await?;
        Ok(if conflict {
            "已应用日程变更"
        } else {
            "已确认加入日历"
        }
        .into())
    }

    async fn publish_confirmation(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut serde_json::Value,
        event: &CalendarEvent,
    ) -> Result<()> {
        let badge = match (card.card_kind.as_str(), event.status.as_str()) {
            ("conflict_update", "cancelled") => "已确认取消日程 ✅",
            ("conflict_update", _) => "已确认更新日程 ✅",
            _ => "已确认入日历 ✅",
        };
        let edit = OutboundCard {
            text: render_calendar_card_text(event, &self.timezone, badge),
            rows: vec![vec![CardButton {
                label: "↩️ 撤回".into(),
                callback_data: encode_card_callback(&card.card_id, "un"),
            }]],
        };
        self.commit_card_edit(channel, card, meta, "confirmed", event.version, edit)
            .await
    }

    pub async fn handle_callback(
        &self,
        channel: &dyn Channel,
        user_id: &str,
        callback_data: &str,
        mailbox_tx: &MailboxSender,
    ) -> Result<String> {
        let Some(parsed) = parse_card_callback(callback_data) else {
            bail!("unrecognized callback_data: {callback_data}");
        };

        let lock = self.lock_for_card(&parsed.card_id).await;
        let _guard = lock.lock().await;

        let Some(mut card) = self.store.get_channel_card(&parsed.card_id)? else {
            return Ok("卡片记录不存在或已过期".to_string());
        };

        let mut meta: serde_json::Value = serde_json::from_str(&card.payload_json)?;
        self.deliver_pending_edit(channel, &card, &mut meta).await?;
        if parsed.op == "ok" {
            return self.confirm_card(channel, &card, &mut meta).await;
        }
        if card.status == "open" && meta.get("confirm_before").is_some() {
            self.confirm_card(channel, &card, &mut meta).await?;
            let Some(updated) = self.store.get_channel_card(&parsed.card_id)? else {
                return Ok("卡片记录不存在或已过期".into());
            };
            card = updated;
            if card.status == "open" {
                return Ok("日程已变更，这张卡片已过期".into());
            }
        }
        let title = meta
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("日程")
            .to_string();

        let hub = self.hub.with_write_key(&format!(
            "card:{}:{}:{}",
            card.card_id, parsed.op, card.target_version
        ));
        match parsed.op.as_str() {
            "ig" => {
                if card.status != "open" {
                    return Ok("该卡片已处理".to_string());
                }
                if card.card_kind == "conflict_update" {
                    let proposed_change = meta
                        .get("conflict")
                        .and_then(|c| c.get("proposed_change"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("日程变更");
                    let _ = self.store.add_dismissed_clue(
                        "agent",
                        None,
                        &format!("用户忽略了日程变更线索：{title}（{proposed_change}）"),
                        Some(&title),
                    );
                    let refreshed = OutboundCard {
                        text: format!("🗑 已忽略变更建议：{title}（原确认日程保持不变）"),
                        rows: vec![],
                    };
                    self.commit_card_edit(
                        channel,
                        &card,
                        &mut meta,
                        "dismissed",
                        card.target_version,
                        refreshed,
                    )
                    .await?;
                    info!(
                        card_id = %card.card_id,
                        event_id = %card.target_id,
                        "0-token conflict update card dismissed without altering confirmed event"
                    );
                    return Ok("已忽略该变更建议，原日程保持不变".to_string());
                }
                let updated = hub
                    .dismiss_calendar_event(&card.target_id, Some(card.target_version))
                    .await?;
                let _ = self.store.add_dismissed_clue(
                    &updated.source,
                    None,
                    &format!("用户忽略了同类日程线索：{}", updated.title),
                    Some(&updated.title),
                );
                let refreshed = OutboundCard {
                    text: format!("🗑 已忽略提案：{title}"),
                    rows: vec![vec![CardButton {
                        label: "↩️ 撤回".to_string(),
                        callback_data: encode_card_callback(&card.card_id, "un"),
                    }]],
                };
                self.commit_card_edit(
                    channel,
                    &card,
                    &mut meta,
                    "dismissed",
                    updated.version,
                    refreshed,
                )
                .await?;
                info!(card_id = %card.card_id, event_id = %card.target_id, "0-token card dismissed");
                Ok("已忽略并记入防打扰样本".to_string())
            }
            "un" => {
                if card.status == "restored" {
                    return Ok("已撤回，无需重复点击".to_string());
                }
                if card.status != "confirmed"
                    && !(card.status == "dismissed" && card.card_kind == "tentative_proposal")
                {
                    return Ok("这张卡片没有可撤回的操作".into());
                }
                let current = hub.get_calendar_event(&card.target_id).await?;
                if current.version != card.target_version {
                    return Ok("日程已变更，这张撤回卡已过期".into());
                }
                let version = Some(card.target_version);
                let restored = match card.card_kind.as_str() {
                    "confirmed_direct" => {
                        hub.cancel_calendar_event(&card.target_id, version).await?
                    }
                    "conflict_update" => {
                        let snapshot = meta
                            .get("undo_patch")
                            .or_else(|| meta.get("previous_snapshot"))
                            .ok_or_else(|| anyhow::anyhow!("missing conflict undo snapshot"))?;
                        let mut rollback: PatchCalendarRequest =
                            serde_json::from_value(snapshot.clone())?;
                        rollback.version = version;
                        hub.patch_calendar_event(&card.target_id, &rollback).await?
                    }
                    _ => {
                        hub.transition_calendar_event(&card.target_id, "restore", version)
                            .await?
                    }
                };
                let refreshed = OutboundCard {
                    text: format!("↩️ 已撤回变更：{title}（当前状态：{}）", restored.status),
                    rows: vec![],
                };
                self.commit_card_edit(
                    channel,
                    &card,
                    &mut meta,
                    "restored",
                    restored.version,
                    refreshed,
                )
                .await?;
                info!(card_id = %card.card_id, event_id = %card.target_id, "0-token card restored");
                Ok("已撤回刚才的操作".to_string())
            }
            "rs" => {
                if card.channel != channel.name()
                    || !matches!(
                        card.card_kind.as_str(),
                        "tentative_proposal" | "conflict_update"
                    )
                    || card.status != "open"
                {
                    return Ok("这张待确认卡片已失效".to_string());
                }
                let prompt = StoredChatReply {
                    chat_id: Some(card.chat_id.clone()),
                    text: "想改到什么时候？".into(),
                    briefing: None,
                    reschedule_prompt: true,
                }
                .into_outbox(format!(
                    "outbox_reschedule_{}",
                    uuid::Uuid::now_v7().simple()
                ))?;
                self.store.queue_reschedule_prompt(
                    channel.name(),
                    &card.chat_id,
                    user_id,
                    &card.target_id,
                    card.target_version,
                    &prompt,
                )?;
                // The periodic recovery loop will deliver it if the mailbox is full.
                let _ = mailbox_tx.try_send(MainEvent::OutboxReady {
                    delivery_id: prompt.delivery_id,
                });
                Ok("直接在聊天框发新时间给我即可".to_string())
            }
            other => bail!("unsupported card action `{other}`"),
        }
    }
}

pub fn render_calendar_card_text(ev: &CalendarEvent, tz: &str, badge: &str) -> String {
    let start_str = format_ms_in_tz(ev.start_at_ms, tz);
    let end_str = format_ms_in_tz(ev.end_at_ms, tz);
    let mut lines = vec![
        format!("📅 {} · {}", ev.title, badge),
        format!("🕒 {start_str} — {end_str}"),
    ];
    if let Some(loc) = ev.location.as_deref().filter(|s| !s.trim().is_empty()) {
        lines.push(format!("📍 {loc}"));
    }
    if !ev.description.trim().is_empty() {
        lines.push(format!("📝 {}", ev.description.trim()));
    }
    lines.join("\n")
}

fn conflict_card(
    card_id: &str,
    conflict: &ConflictUpdateItem,
    current: &CalendarEvent,
    patch: Option<&PatchCalendarRequest>,
    tz: &str,
) -> OutboundCard {
    let mut buttons = Vec::new();
    if patch.is_some() {
        buttons.push(("✅ 确认", "ok"));
    }
    if current.status == "confirmed" {
        buttons.push(("🕒 改期", "rs"));
    }
    buttons.push(("🗑 忽略", "ig"));
    OutboundCard {
        text: conflict_preview(&current.title, conflict, current, patch, tz),
        rows: vec![
            buttons
                .into_iter()
                .map(|(label, op)| CardButton {
                    label: label.into(),
                    callback_data: encode_card_callback(card_id, op),
                })
                .collect(),
        ],
    }
}

pub fn render_conflict_update_card_text(
    title: &str,
    conflict: &ConflictUpdateItem,
    current: Option<&CalendarEvent>,
    tz: &str,
) -> String {
    let Some(current) = current else {
        return format!(
            "⚠️ {title} · 等待核对当前日程\n线索：{}",
            conflict.proposed_change.trim()
        );
    };
    let patch = build_conflict_patch(conflict, current, tz).ok().flatten();
    conflict_preview(title, conflict, current, patch.as_ref(), tz)
}

fn conflict_preview(
    title: &str,
    conflict: &ConflictUpdateItem,
    current: &CalendarEvent,
    patch: Option<&PatchCalendarRequest>,
    tz: &str,
) -> String {
    let mut lines = vec![format!("⚠️ {title} · 日程变更待核实")];
    if let Some(patch) = patch {
        if let Some(title) = &patch.title {
            lines.push(format!("标题改为「{title}」"));
        }
        if let Some(Some(location)) = &patch.location {
            lines.push(format!(
                "📍 {} → {location}",
                current.location.as_deref().unwrap_or("未设置地点")
            ));
        }
        if patch.start_at_ms.is_some() || patch.end_at_ms.is_some() {
            lines.push(format!(
                "原时间 {} — {}",
                format_ms_in_tz(current.start_at_ms, tz),
                format_ms_in_tz(current.end_at_ms, tz)
            ));
            lines.push(format!(
                "新时间 {} — {}",
                format_ms_in_tz(patch.start_at_ms.unwrap_or(current.start_at_ms), tz),
                format_ms_in_tz(patch.end_at_ms.unwrap_or(current.end_at_ms), tz)
            ));
        }
        if patch.status.as_deref() == Some("cancelled") {
            lines.push("取消整场日程".into());
        }
    } else {
        lines.push(format!("线索：{}", conflict.proposed_change.trim()));
        lines.push("没有可确认的日程变更".into());
    }
    lines.join("\n")
}

fn build_conflict_patch(
    conflict: &ConflictUpdateItem,
    current: &CalendarEvent,
    tz: &str,
) -> Result<Option<PatchCalendarRequest>> {
    if current.status != "confirmed" {
        return Ok(None);
    }
    let (start, end) = crate::patrol::resolved_conflict_times(conflict, current, tz)?;
    let clean = |s: &Option<String>| {
        s.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let title = clean(&conflict.new_title);
    let location = clean(&conflict.new_location).map(Some);
    if start.is_none()
        && end.is_none()
        && title.is_none()
        && location.is_none()
        && !conflict.cancel_event
    {
        return Ok(None);
    }
    Ok(Some(PatchCalendarRequest {
        version: Some(current.version),
        title,
        location,
        start_at_ms: start,
        end_at_ms: end,
        status: conflict.cancel_event.then(|| "cancelled".to_owned()),
        ..Default::default()
    }))
}
