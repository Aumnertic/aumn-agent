pub mod attachments;
mod cal_todo;
pub mod controls;
pub mod onebot;
pub mod telegram;

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::{Arc, Weak};

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::cal_client::{CalClient, CalendarEvent, PatchCalendarRequest};
use crate::inbox_client::http_status;
use crate::mailbox::{ConflictUpdateItem, MailboxSender, MainEvent};
use crate::main_agent::StoredChatReply;
use crate::store::{ChannelCard, Store, generate_short_card_id, now_ms};
use crate::tools::format_ms_in_tz;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelCapabilities {
    pub native_buttons: bool,
    pub editable_cards: bool,
    pub typing_indicator: bool,
}

impl Default for ChannelCapabilities {
    fn default() -> Self {
        Self {
            native_buttons: true,
            editable_cards: true,
            typing_indicator: false,
        }
    }
}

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuickReplyOption {
    pub num: usize,
    pub label: String,
    pub callback: String,
}

#[derive(Debug, Clone)]
pub struct QuickReplyOutcome {
    pub card_id: String,
    pub op: String,
    pub toast: String,
    pub card_message_sent: bool,
    pub reschedule_delivery_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlledCardAction {
    CalEventTransition {
        event_id: String,
        confirm_action: String,
        #[serde(default)]
        dismiss_action: Option<String>,
        #[serde(default)]
        undo_action: Option<String>,
    },
    CalTodoTransition {
        todo_id: String,
        confirm_action: String,
        #[serde(default)]
        dismiss_action: Option<String>,
    },
    HookToggle {
        hook_name: String,
        enable_on_confirm: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlledCardSpec {
    pub target_id: String,
    pub target_version: i64,
    pub title: String,
    pub body_text: String,
    pub confirm_label: String,
    #[serde(default)]
    pub dismiss_label: Option<String>,
    pub action: ControlledCardAction,
}

#[async_trait]
pub trait Channel: Send + Sync {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities::default()
    }
    fn is_enabled(&self) -> bool {
        true
    }
    fn is_user_authorized(&self, _user_id: &str) -> Result<bool> {
        Ok(true)
    }
    fn default_chat_id(&self) -> Option<String>;
    /// Publish activity while this future is polled. Dropping it stops refreshes.
    async fn keep_typing(&self, _chat_id: &str) -> Infallible {
        std::future::pending().await
    }
    async fn attachments(
        &self,
        _id: i64,
        _workspace: &crate::tools::WorkspacePolicy,
    ) -> Result<Vec<attachments::Attachment>> {
        Ok(Vec::new())
    }
    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String>;
    async fn send_outbox_text(&self, chat_id: &str, text: &str, _delivery_id: &str) -> Result<()> {
        self.send_text(chat_id, text).await?;
        Ok(())
    }
    /// Deliver separate texts in order under one durable delivery ID.
    async fn send_outbox_texts(
        &self,
        store: &Store,
        chat_id: &str,
        texts: &[String],
        delivery_id: &str,
    ) -> Result<()> {
        let sent = store.outbox_text_parts_sent(delivery_id)?;
        for (index, text) in texts.iter().enumerate().skip(sent) {
            self.send_text(chat_id, text).await?;
            store.mark_outbox_text_part(delivery_id, index)?;
        }
        Ok(())
    }
    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String>;
    async fn send_proactive_text(&self, chat_id: &str, text: &str) -> Result<String> {
        self.send_text(chat_id, text).await
    }
    async fn send_proactive_outbox_text(
        &self,
        chat_id: &str,
        text: &str,
        delivery_id: &str,
    ) -> Result<()> {
        self.send_outbox_text(chat_id, text, delivery_id).await
    }
    async fn send_proactive_outbox_texts(
        &self,
        store: &Store,
        chat_id: &str,
        texts: &[String],
        delivery_id: &str,
    ) -> Result<()> {
        let sent = store.outbox_text_parts_sent(delivery_id)?;
        for (index, text) in texts.iter().enumerate().skip(sent) {
            self.send_proactive_text(chat_id, text).await?;
            store.mark_outbox_text_part(delivery_id, index)?;
        }
        Ok(())
    }
    async fn send_proactive_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        self.send_card(chat_id, card).await
    }
    async fn edit_card(&self, chat_id: &str, message_id: &str, card: &OutboundCard) -> Result<()>;
    async fn run_inbound_loop(
        self: Arc<Self>,
        mailbox_tx: MailboxSender,
        card_router: Arc<CardRouter>,
        shutdown: CancellationToken,
    ) -> Result<()>;
}

#[derive(Clone)]
pub struct ChannelRegistry {
    primary: Arc<dyn Channel>,
    channels: BTreeMap<String, Arc<dyn Channel>>,
}

impl ChannelRegistry {
    pub fn new(primary: Arc<dyn Channel>) -> Self {
        let mut channels = BTreeMap::new();
        channels.insert(primary.name().to_string(), Arc::clone(&primary));
        Self { primary, channels }
    }

    pub fn register(&mut self, channel: Arc<dyn Channel>) {
        self.channels.insert(channel.name().to_string(), channel);
    }

    pub fn with_channel(mut self, channel: Arc<dyn Channel>) -> Self {
        self.register(channel);
        self
    }

    pub fn primary(&self) -> &Arc<dyn Channel> {
        &self.primary
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Channel>> {
        self.channels.get(name)
    }

    pub fn resolve(&self, name: Option<&str>) -> Arc<dyn Channel> {
        name.and_then(|n| self.channels.get(n))
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::clone(&self.primary))
    }

    /// A stored chat ID is meaningful only on the channel it came from.
    pub(crate) fn for_delivery(&self, name: Option<&str>) -> Option<Arc<dyn Channel>> {
        match name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => self.channels.get(name).cloned(),
            None => Some(Arc::clone(&self.primary)),
        }
    }

    pub fn any_enabled(&self) -> bool {
        self.channels.values().any(|ch| ch.is_enabled())
    }

    pub fn enabled_channel_names(&self) -> impl Iterator<Item = &str> {
        self.channels
            .iter()
            .filter_map(|(name, ch)| ch.is_enabled().then_some(name.as_str()))
    }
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

fn short_card_tag(card_id: &str) -> String {
    let chars: Vec<char> = card_id.chars().collect();
    if chars.len() <= 4 {
        card_id.to_string()
    } else {
        chars[chars.len() - 4..].iter().collect()
    }
}

pub(crate) struct ParsedQuickReplyCmd<'a> {
    pub(crate) tag: Option<&'a str>,
    pub(crate) num: usize,
}

pub(crate) fn parse_quick_reply_command(raw: &str) -> Option<ParsedQuickReplyCmd<'_>> {
    let trimmed = raw.trim();
    if let Some((left, right)) = trimmed.split_once('.').or_else(|| trimmed.split_once(' ')) {
        let tag = left.trim().strip_prefix('#').unwrap_or(left.trim());
        let num_str = right.trim();
        if (3..=12).contains(&tag.len())
            && tag.bytes().all(|b| b.is_ascii_alphanumeric())
            && !num_str.is_empty()
            && num_str.len() <= 2
            && num_str.bytes().all(|b| b.is_ascii_digit())
            && let Ok(num) = num_str.parse::<usize>()
            && num > 0
        {
            return Some(ParsedQuickReplyCmd {
                tag: Some(tag),
                num,
            });
        }
    }
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed).trim();
    let num = digits.parse::<usize>().ok()?;
    if num == 0 || digits.len() > 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(ParsedQuickReplyCmd { tag: None, num })
}

pub(crate) fn render_degraded_card(card: &OutboundCard) -> (String, Vec<QuickReplyOption>) {
    let mut options = Vec::new();
    for row in &card.rows {
        for btn in row {
            options.push(QuickReplyOption {
                num: options.len() + 1,
                label: btn.label.clone(),
                callback: btn.callback_data.clone(),
            });
        }
    }
    if options.is_empty() {
        return (card.text.clone(), options);
    }
    let lines = options
        .iter()
        .map(|opt| format!("{}. {}", opt.num, opt.label))
        .collect::<Vec<_>>()
        .join("\n");
    let tag_hint = options
        .first()
        .and_then(|opt| parse_card_callback(&opt.callback))
        .map(|parsed| short_card_tag(&parsed.card_id))
        .map(|tag| format!("（短码 #{tag}，多卡并存时可回复 #{tag}.1）"))
        .unwrap_or_default();
    (
        format!("{}\n\n回复数字执行操作{tag_hint}：\n{lines}", card.text),
        options,
    )
}

/// 0-Token interactive card router (`DESIGN.md §4.3` & `TODO.md §7.3.5 / §7.4`):
/// Serializes callbacks per `card_id`, executes pre-recorded controlled actions against `aumn-cal`
/// or local `agent.db`, and automatically adapts between inline button cards and numbered quick replies.
pub struct CardRouter {
    store: Store,
    cal: CalClient,
    timezone: String,
    card_locks: Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

impl CardRouter {
    pub fn new(store: Store, cal: CalClient, timezone: impl Into<String>) -> Self {
        Self {
            store,
            cal,
            timezone: timezone.into(),
            card_locks: Mutex::new(HashMap::new()),
        }
    }

    async fn lock_for_card(&self, card_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.card_locks.lock().await;
        if let Some(lock) = map.get(card_id).and_then(Weak::upgrade) {
            return lock;
        }
        map.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(Mutex::new(()));
        map.insert(card_id.to_string(), Arc::downgrade(&lock));
        lock
    }

    async fn dispatch_new_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        outbound: &OutboundCard,
        meta: &mut serde_json::Value,
        proactive: bool,
    ) -> Result<String> {
        if channel.capabilities().native_buttons {
            if proactive {
                channel.send_proactive_card(chat_id, outbound).await
            } else {
                channel.send_card(chat_id, outbound).await
            }
        } else {
            let (text, options) = render_degraded_card(outbound);
            meta["quick_replies"] = serde_json::to_value(options)?;
            if proactive {
                channel.send_proactive_text(chat_id, &text).await
            } else {
                channel.send_text(chat_id, &text).await
            }
        }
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
        let mut meta = json!({
            "title": event.title,
            "description": event.description,
            "location": event.location,
            "start_at_ms": event.start_at_ms,
            "end_at_ms": event.end_at_ms,
            "source": event.source,
            "source_inbox_id": event.source_inbox_id,
            "base_text": text,
        });
        if !channel.capabilities().native_buttons {
            let (_, options) = render_degraded_card(&outbound);
            meta["quick_replies"] = serde_json::to_value(options)?;
        }

        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "tentative_proposal".to_string(),
            target_id: event.id.clone(),
            target_version: event.version,
            payload_json: serde_json::to_string(&meta)?,
            status: "open".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;

        let msg_id = self
            .dispatch_new_card(channel, chat_id, &outbound, &mut meta, true)
            .await?;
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
        self.send_conflict_update_card_with_notification(
            channel, chat_id, dedup_key, conflict, false,
        )
        .await
    }

    pub(crate) async fn send_conflict_update_card_with_notification(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        dedup_key: &str,
        conflict: &ConflictUpdateItem,
        proactive: bool,
    ) -> Result<String> {
        if let Some(existing) = self.store.find_existing_sent_conflict_card(
            channel.name(),
            chat_id,
            &conflict.existing_event_id,
            dedup_key,
        )? {
            return Ok(existing.card_id);
        }

        let current = self.cal.get_event(&conflict.existing_event_id).await?;
        let card_id = generate_short_card_id();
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
        let mut meta = json!({
            "dedup_key": dedup_key,
            "title": current.title,
            "conflict": conflict,
            "patch": patch,
            "base_text": outbound.text,
        });
        if !channel.capabilities().native_buttons {
            let (_, options) = render_degraded_card(&outbound);
            meta["quick_replies"] = serde_json::to_value(options)?;
        }

        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "conflict_update".to_string(),
            target_id: conflict.existing_event_id.clone(),
            target_version: current.version,
            payload_json: serde_json::to_string(&meta)?,
            status: "open".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;

        let msg_id = self
            .dispatch_new_card(channel, chat_id, &outbound, &mut meta, proactive)
            .await?;
        self.store.update_card_message_id(&card_id, &msg_id)?;
        Ok(card_id)
    }

    pub async fn send_confirmed_undo_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        event: &CalendarEvent,
    ) -> Result<String> {
        let send_lock = self
            .lock_for_card(&format!(
                "undo:confirmed:{}:{chat_id}:{}:{}",
                channel.name(),
                event.id,
                event.version
            ))
            .await;
        let _guard = send_lock.lock().await;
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
        let mut meta = json!({
            "issued_version": event.version,
            "title": event.title,
            "start_at_ms": event.start_at_ms,
            "end_at_ms": event.end_at_ms,
            "base_text": text,
        });
        if !channel.capabilities().native_buttons {
            let (_, options) = render_degraded_card(&outbound);
            meta["quick_replies"] = serde_json::to_value(options)?;
        }

        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "confirmed_direct".to_string(),
            target_id: event.id.clone(),
            target_version: event.version,
            payload_json: serde_json::to_string(&meta)?,
            status: "confirmed".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;

        let msg_id = self
            .dispatch_new_card(channel, chat_id, &outbound, &mut meta, false)
            .await?;
        self.store.update_card_message_id(&card_id, &msg_id)?;
        Ok(card_id)
    }

    pub async fn send_rescheduled_undo_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        event: &CalendarEvent,
    ) -> Result<String> {
        let send_lock = self
            .lock_for_card(&format!(
                "undo:rescheduled:{}:{chat_id}:{}:{}",
                channel.name(),
                event.id,
                event.version
            ))
            .await;
        let _guard = send_lock.lock().await;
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
        let mut meta = json!({
            "issued_version": event.version,
            "title": event.title,
            "start_at_ms": event.start_at_ms,
            "end_at_ms": event.end_at_ms,
            "base_text": text,
        });
        if !channel.capabilities().native_buttons {
            let (_, options) = render_degraded_card(&outbound);
            meta["quick_replies"] = serde_json::to_value(options)?;
        }

        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "rescheduled_direct".to_string(),
            target_id: event.id.clone(),
            target_version: event.version,
            payload_json: serde_json::to_string(&meta)?,
            status: "confirmed".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;

        let msg_id = self
            .dispatch_new_card(channel, chat_id, &outbound, &mut meta, false)
            .await?;
        self.store.update_card_message_id(&card_id, &msg_id)?;
        Ok(card_id)
    }

    pub async fn send_controlled_action_card(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        spec: &ControlledCardSpec,
    ) -> Result<String> {
        if let Some(existing) = self.store.find_existing_sent_card(
            channel.name(),
            chat_id,
            "controlled_action",
            &spec.target_id,
        )? && existing.target_version == spec.target_version
        {
            return Ok(existing.card_id);
        }

        let card_id = generate_short_card_id();
        let mut buttons = vec![CardButton {
            label: spec.confirm_label.clone(),
            callback_data: encode_card_callback(&card_id, "ok"),
        }];
        if let Some(dismiss_label) = &spec.dismiss_label {
            buttons.push(CardButton {
                label: dismiss_label.clone(),
                callback_data: encode_card_callback(&card_id, "ig"),
            });
        }
        let outbound = OutboundCard {
            text: spec.body_text.clone(),
            rows: vec![buttons],
        };
        let now = now_ms();
        let mut meta = json!({
            "title": spec.title,
            "spec": spec,
        });
        if !channel.capabilities().native_buttons {
            let (_, options) = render_degraded_card(&outbound);
            meta["quick_replies"] = serde_json::to_value(options)?;
        }
        self.store.insert_channel_card(&ChannelCard {
            card_id: card_id.clone(),
            channel: channel.name().to_string(),
            chat_id: chat_id.to_string(),
            message_id: String::new(),
            card_kind: "controlled_action".to_string(),
            target_id: spec.target_id.clone(),
            target_version: spec.target_version,
            payload_json: serde_json::to_string(&meta)?,
            status: "open".to_string(),
            created_at_ms: now,
            updated_at_ms: now,
        })?;
        let msg_id = self
            .dispatch_new_card(channel, chat_id, &outbound, &mut meta, false)
            .await?;
        self.store.update_card_message_id(&card_id, &msg_id)?;
        Ok(card_id)
    }

    async fn deliver_pending_edit(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut serde_json::Value,
    ) -> Result<bool> {
        let Some(pending) = meta.get("pending_edit") else {
            return Ok(false);
        };
        let edit = serde_json::from_value::<OutboundCard>(pending.clone())?;
        if channel.capabilities().native_buttons && channel.capabilities().editable_cards {
            channel
                .edit_card(&card.chat_id, &card.message_id, &edit)
                .await?;
            meta.as_object_mut().unwrap().remove("pending_edit");
        } else {
            let (degraded_text, options) = render_degraded_card(&edit);
            channel.send_text(&card.chat_id, &degraded_text).await?;
            meta.as_object_mut().unwrap().remove("pending_edit");
            meta["quick_replies"] = serde_json::to_value(options)?;
        }
        meta["displayed_status"] = json!(card.status);
        self.store.update_channel_card_state(
            &card.card_id,
            &card.status,
            Some(card.target_version),
            &serde_json::to_string(meta)?,
        )?;
        Ok(true)
    }

    async fn commit_card_edit(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut serde_json::Value,
        status: &str,
        version: i64,
        edit: OutboundCard,
    ) -> Result<bool> {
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
    ) -> Result<(String, bool)> {
        if card.status == "confirmed" {
            let mut sent = false;
            if meta["displayed_status"] != "confirmed"
                && matches!(
                    card.card_kind.as_str(),
                    "tentative_proposal" | "conflict_update"
                )
            {
                let event = self.cal.get_event(&card.target_id).await?;
                if event.version != card.target_version {
                    return Ok(("日程已变更，这张卡片已过期".into(), false));
                }
                sent = self
                    .publish_confirmation(channel, card, meta, &event)
                    .await?;
            }
            return Ok(("这张卡片已确认处理".into(), sent));
        }
        if card.status != "open" {
            return Ok(("这张卡片已失效".into(), false));
        }
        let cal = self
            .cal
            .with_write_key(&format!("card:{}:ok:{}", card.card_id, card.target_version));
        let current = cal.get_event(&card.target_id).await?;
        let conflict = card.card_kind == "conflict_update";
        let patch = if conflict {
            let Some(stored) = meta.get("patch") else {
                if current.version != card.target_version || current.status != "confirmed" {
                    return Ok(("日程已变更，这张卡片已过期".into(), false));
                }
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
                let sent = self
                    .commit_card_edit(channel, card, meta, "superseded", card.target_version, edit)
                    .await?;
                return Ok(("请核对新卡上的变更".into(), sent));
            };
            let Some(patch) =
                serde_json::from_value::<Option<PatchCalendarRequest>>(stored.clone())?
            else {
                return Ok(("没有可确认的日程变更".into(), false));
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
                    return Ok(("日程已变更，这张卡片已过期".into(), false));
                }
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
                return Ok(("日程已变更，这张卡片已过期".into(), false));
            }
            let result = if conflict {
                cal.patch_event(&card.target_id, &patch).await
            } else {
                cal.confirm_event(&card.target_id, Some(card.target_version))
                    .await
            };
            match result {
                Ok(event) => event,
                Err(err) if http_status(&err).is_some_and(|s| matches!(s.as_u16(), 409 | 412)) => {
                    self.store
                        .update_channel_card_status(&card.card_id, "superseded", None)?;
                    return Ok(("日程已变更，这张卡片已过期".into(), false));
                }
                Err(err) => return Err(err),
            }
        };
        meta.as_object_mut().unwrap().remove("confirm_before");
        let sent = self
            .publish_confirmation(channel, card, meta, &updated)
            .await?;
        Ok((
            if conflict {
                "已应用日程变更"
            } else {
                "已确认加入日历"
            }
            .into(),
            sent,
        ))
    }

    async fn publish_confirmation(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut serde_json::Value,
        event: &CalendarEvent,
    ) -> Result<bool> {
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

    async fn handle_controlled_card(
        &self,
        channel: &dyn Channel,
        card: &ChannelCard,
        meta: &mut serde_json::Value,
        op: &str,
    ) -> Result<(String, bool)> {
        let spec: ControlledCardSpec = serde_json::from_value(meta["spec"].clone())?;
        let cal = self.cal.with_write_key(&format!(
            "card:{}:{op}:{}",
            card.card_id, card.target_version
        ));
        match (op, &spec.action) {
            (
                "ok",
                ControlledCardAction::CalEventTransition {
                    event_id,
                    confirm_action,
                    undo_action,
                    ..
                },
            ) => {
                if card.status != "open" {
                    return Ok(("这张卡片已处理".into(), false));
                }
                let updated = cal
                    .transition_event(event_id, confirm_action, Some(card.target_version))
                    .await?;
                let rows = if undo_action.is_some() {
                    vec![vec![CardButton {
                        label: "↩️ 撤回".into(),
                        callback_data: encode_card_callback(&card.card_id, "un"),
                    }]]
                } else {
                    vec![]
                };
                let sent = self
                    .commit_card_edit(
                        channel,
                        card,
                        meta,
                        "confirmed",
                        updated.version,
                        OutboundCard {
                            text: format!("✅ 已执行：{}", spec.title),
                            rows,
                        },
                    )
                    .await?;
                Ok(("操作已确认".into(), sent))
            }
            (
                "ig",
                ControlledCardAction::CalEventTransition {
                    event_id,
                    dismiss_action,
                    ..
                },
            ) => {
                if card.status != "open" {
                    return Ok(("该卡片已处理".into(), false));
                }
                let next_ver = if let Some(action) = dismiss_action {
                    cal.transition_event(event_id, action, Some(card.target_version))
                        .await?
                        .version
                } else {
                    card.target_version
                };
                let sent = self
                    .commit_card_edit(
                        channel,
                        card,
                        meta,
                        "dismissed",
                        next_ver,
                        OutboundCard {
                            text: format!("🗑 已忽略：{}", spec.title),
                            rows: vec![],
                        },
                    )
                    .await?;
                Ok(("已忽略".into(), sent))
            }
            (
                "un",
                ControlledCardAction::CalEventTransition {
                    event_id,
                    undo_action: Some(undo),
                    ..
                },
            ) => {
                if card.status != "confirmed" {
                    return Ok(("这张卡片没有可撤回的操作".into(), false));
                }
                let restored = cal
                    .transition_event(event_id, undo, Some(card.target_version))
                    .await?;
                let sent = self
                    .commit_card_edit(
                        channel,
                        card,
                        meta,
                        "restored",
                        restored.version,
                        OutboundCard {
                            text: format!("↩️ 已撤回：{}", spec.title),
                            rows: vec![],
                        },
                    )
                    .await?;
                Ok(("已撤回刚才的操作".into(), sent))
            }
            (
                "ok",
                ControlledCardAction::CalTodoTransition {
                    todo_id,
                    confirm_action,
                    ..
                },
            ) => {
                if card.status != "open" {
                    return Ok(("这张卡片已处理".into(), false));
                }
                let updated = cal
                    .transition_todo(todo_id, confirm_action, Some(card.target_version))
                    .await?;
                let sent = self
                    .commit_card_edit(
                        channel,
                        card,
                        meta,
                        "confirmed",
                        updated.version,
                        OutboundCard {
                            text: format!("✅ 已确认待办：{}", updated.title),
                            rows: vec![],
                        },
                    )
                    .await?;
                Ok(("已确认待办".into(), sent))
            }
            (
                "ig",
                ControlledCardAction::CalTodoTransition {
                    todo_id,
                    dismiss_action,
                    ..
                },
            ) => {
                if card.status != "open" {
                    return Ok(("该卡片已处理".into(), false));
                }
                let next_ver = if let Some(action) = dismiss_action {
                    cal.transition_todo(todo_id, action, Some(card.target_version))
                        .await?
                        .version
                } else {
                    card.target_version
                };
                let sent = self
                    .commit_card_edit(
                        channel,
                        card,
                        meta,
                        "dismissed",
                        next_ver,
                        OutboundCard {
                            text: format!("🗑 已忽略待办：{}", spec.title),
                            rows: vec![],
                        },
                    )
                    .await?;
                Ok(("已忽略待办".into(), sent))
            }
            (
                "ok",
                ControlledCardAction::HookToggle {
                    hook_name,
                    enable_on_confirm,
                },
            ) => {
                if card.status != "open" {
                    return Ok(("该卡片已处理".into(), false));
                }
                let key = format!("card:{}:ok:{}", card.card_id, card.target_version);
                self.store
                    .set_hook_enabled_once(Some(&key), hook_name, *enable_on_confirm)?;
                let label = if *enable_on_confirm {
                    "已启用 Hook"
                } else {
                    "已停用 Hook"
                };
                let sent = self
                    .commit_card_edit(
                        channel,
                        card,
                        meta,
                        "confirmed",
                        card.target_version + 1,
                        OutboundCard {
                            text: format!("✅ {label}：{hook_name}"),
                            rows: vec![],
                        },
                    )
                    .await?;
                Ok((label.into(), sent))
            }
            ("ig", ControlledCardAction::HookToggle { .. }) => {
                if card.status != "open" {
                    return Ok(("该卡片已处理".into(), false));
                }
                let sent = self
                    .commit_card_edit(
                        channel,
                        card,
                        meta,
                        "dismissed",
                        card.target_version,
                        OutboundCard {
                            text: format!("🗑 已忽略：{}", spec.title),
                            rows: vec![],
                        },
                    )
                    .await?;
                Ok(("已忽略".into(), sent))
            }
            _ => bail!("unsupported controlled card action `{op}`"),
        }
    }

    pub async fn try_match_quick_reply(
        &self,
        channel: &dyn Channel,
        chat_id: &str,
        user_id: &str,
        text: &str,
        mailbox_tx: Option<&MailboxSender>,
        inbound_update_id: Option<i64>,
    ) -> Result<Option<QuickReplyOutcome>> {
        #[derive(Serialize, Deserialize)]
        struct BoundQuickReply {
            card_id: String,
            callback: String,
        }

        let binding_key =
            inbound_update_id.map(|uid| format!("inbound:{}:{uid}:quick_reply", channel.name()));
        let bound = match binding_key.as_deref() {
            Some(key) => self.store.tool_result::<BoundQuickReply>(key)?,
            None => None,
        };

        let (card, callback) = if let Some(bound) = bound {
            let Some(card) = self.store.get_channel_card(&bound.card_id)? else {
                return Ok(Some(QuickReplyOutcome {
                    card_id: bound.card_id,
                    op: String::new(),
                    toast: "卡片记录不存在或已过期".into(),
                    card_message_sent: false,
                    reschedule_delivery_id: None,
                }));
            };
            (card, bound.callback)
        } else {
            let Some(cmd) = parse_quick_reply_command(text) else {
                return Ok(None);
            };
            let cards =
                self.store
                    .list_recent_channel_cards_for_chat(channel.name(), chat_id, 10)?;
            let mut active: Vec<(ChannelCard, Vec<serde_json::Value>)> = Vec::new();
            for card in cards {
                let meta: serde_json::Value = serde_json::from_str(&card.payload_json)?;
                let Some(options) = meta.get("quick_replies").and_then(|v| v.as_array()) else {
                    continue;
                };
                if options.is_empty() {
                    continue;
                }
                active.push((card, options.clone()));
            }
            if active.is_empty() {
                return Ok(None);
            }

            let target = if let Some(tag) = cmd.tag {
                let tag_lower = tag.to_ascii_lowercase();
                let matching: Vec<(ChannelCard, String)> = active
                    .into_iter()
                    .filter(|(card, _)| card.card_id.to_ascii_lowercase().ends_with(&tag_lower))
                    .filter_map(|(card, options)| {
                        options
                            .iter()
                            .find(|opt| opt["num"].as_u64() == Some(cmd.num as u64))
                            .and_then(|opt| opt["callback"].as_str().map(str::to_owned))
                            .map(|cb| (card, cb))
                    })
                    .collect();
                if matching.len() > 1 {
                    return Ok(Some(QuickReplyOutcome {
                        card_id: String::new(),
                        op: "ambiguous".into(),
                        toast: format!("匹配到多张以 `{tag}` 结尾的卡片，请提供更完整的卡片短码"),
                        card_message_sent: false,
                        reschedule_delivery_id: None,
                    }));
                }
                matching.into_iter().next()
            } else if active.len() > 1 {
                let sample_tag = short_card_tag(&active[0].0.card_id);
                return Ok(Some(QuickReplyOutcome {
                    card_id: String::new(),
                    op: "ambiguous".into(),
                    toast: format!(
                        "当前有 {} 张待操作卡片，请带短码回复（例如 #{sample_tag}.{}）",
                        active.len(),
                        cmd.num
                    ),
                    card_message_sent: false,
                    reschedule_delivery_id: None,
                }));
            } else {
                let (card, options) = active.into_iter().next().unwrap();
                options
                    .iter()
                    .find(|opt| opt["num"].as_u64() == Some(cmd.num as u64))
                    .and_then(|opt| opt["callback"].as_str().map(str::to_owned))
                    .map(|cb| (card, cb))
            };

            let Some((card, callback)) = target else {
                return Ok(None);
            };
            if let Some(key) = binding_key.as_deref() {
                self.store.save_tool_result(
                    key,
                    &BoundQuickReply {
                        card_id: card.card_id.clone(),
                        callback: callback.clone(),
                    },
                )?;
            }
            (card, callback)
        };

        let op = parse_card_callback(&callback)
            .map(|p| p.op)
            .unwrap_or_default();
        let (toast, reschedule_delivery_id, sent_edit) = self
            .handle_callback_inner(channel, user_id, &callback, mailbox_tx, inbound_update_id)
            .await?;
        let card_message_sent = !channel.capabilities().editable_cards && sent_edit;
        Ok(Some(QuickReplyOutcome {
            card_id: card.card_id,
            op,
            toast,
            card_message_sent,
            reschedule_delivery_id,
        }))
    }

    pub async fn handle_callback(
        &self,
        channel: &dyn Channel,
        user_id: &str,
        callback_data: &str,
        mailbox_tx: &MailboxSender,
    ) -> Result<String> {
        self.handle_callback_for_update(channel, user_id, callback_data, mailbox_tx, None)
            .await
    }

    pub async fn handle_callback_for_update(
        &self,
        channel: &dyn Channel,
        user_id: &str,
        callback_data: &str,
        mailbox_tx: &MailboxSender,
        inbound_update_id: Option<i64>,
    ) -> Result<String> {
        let (toast, _, _) = self
            .handle_callback_inner(
                channel,
                user_id,
                callback_data,
                Some(mailbox_tx),
                inbound_update_id,
            )
            .await?;
        Ok(toast)
    }

    async fn handle_callback_inner(
        &self,
        channel: &dyn Channel,
        user_id: &str,
        callback_data: &str,
        mailbox_tx: Option<&MailboxSender>,
        inbound_update_id: Option<i64>,
    ) -> Result<(String, Option<String>, bool)> {
        let Some(parsed) = parse_card_callback(callback_data) else {
            bail!("unrecognized callback_data: {callback_data}");
        };

        let lock = self.lock_for_card(&parsed.card_id).await;
        let _guard = lock.lock().await;

        let Some(mut card) = self.store.get_channel_card(&parsed.card_id)? else {
            return Ok(("卡片记录不存在或已过期".to_string(), None, false));
        };

        let mut meta: serde_json::Value = serde_json::from_str(&card.payload_json)?;
        let mut sent_pending = self.deliver_pending_edit(channel, &card, &mut meta).await?;
        if card.card_kind == "controlled_action" {
            let (toast, sent_edit) = self
                .handle_controlled_card(channel, &card, &mut meta, &parsed.op)
                .await?;
            return Ok((toast, None, sent_pending || sent_edit));
        }
        if Self::is_todo_card(&card) {
            let (toast, sent_edit) = self
                .handle_todo_card(channel, &card, &mut meta, &parsed.op)
                .await?;
            return Ok((toast, None, sent_pending || sent_edit));
        }
        if parsed.op == "ok" {
            let (toast, sent_edit) = self.confirm_card(channel, &card, &mut meta).await?;
            return Ok((toast, None, sent_pending || sent_edit));
        }
        if card.status == "open" && meta.get("confirm_before").is_some() {
            let (_, sent_edit) = self.confirm_card(channel, &card, &mut meta).await?;
            sent_pending |= sent_edit;
            let Some(updated) = self.store.get_channel_card(&parsed.card_id)? else {
                return Ok(("卡片记录不存在或已过期".into(), None, sent_pending));
            };
            card = updated;
            if card.status == "open" {
                return Ok(("日程已变更，这张卡片已过期".into(), None, sent_pending));
            }
        }
        let title = meta
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("日程")
            .to_string();

        let cal = self.cal.with_write_key(&format!(
            "card:{}:{}:{}",
            card.card_id, parsed.op, card.target_version
        ));
        match parsed.op.as_str() {
            "ig" => {
                if card.status != "open" {
                    return Ok(("该卡片已处理".to_string(), None, sent_pending));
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
                    let sent_edit = self
                        .commit_card_edit(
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
                    return Ok((
                        "已忽略该变更建议，原日程保持不变".to_string(),
                        None,
                        sent_pending || sent_edit,
                    ));
                }
                let result = cal
                    .dismiss_event(&card.target_id, Some(card.target_version))
                    .await;
                let updated = match result {
                    Ok(event) => event,
                    Err(error) if http_status(&error).is_some_and(|s| s.as_u16() == 409) => {
                        return Ok(("日程已变更，这张卡片已过期".into(), None, sent_pending));
                    }
                    Err(error) => return Err(error),
                };
                let refreshed = OutboundCard {
                    text: format!("🗑 已忽略提案：{title}"),
                    rows: vec![vec![CardButton {
                        label: "↩️ 撤回".to_string(),
                        callback_data: encode_card_callback(&card.card_id, "un"),
                    }]],
                };
                meta["pending_edit"] = serde_json::to_value(refreshed)?;
                self.store.dismiss_calendar_card(
                    &card.card_id,
                    updated.version,
                    &serde_json::to_string(&meta)?,
                    &updated.source,
                    &updated.title,
                )?;
                let dismissed = ChannelCard {
                    status: "dismissed".into(),
                    target_version: updated.version,
                    ..card
                };
                let sent_edit = self
                    .deliver_pending_edit(channel, &dismissed, &mut meta)
                    .await?;
                info!(card_id = %dismissed.card_id, event_id = %dismissed.target_id, "0-token card dismissed");
                Ok((
                    "已忽略并记入防打扰样本".to_string(),
                    None,
                    sent_pending || sent_edit,
                ))
            }
            "un" => {
                if card.status == "restored" {
                    return Ok(("已撤回，无需重复点击".to_string(), None, sent_pending));
                }
                if card.status != "confirmed"
                    && !(card.status == "dismissed" && card.card_kind == "tentative_proposal")
                {
                    return Ok(("这张卡片没有可撤回的操作".into(), None, sent_pending));
                }
                let version = Some(card.target_version);
                let result = match card.card_kind.as_str() {
                    "confirmed_direct" => cal.cancel_event(&card.target_id, version).await,
                    _ => {
                        cal.transition_event(&card.target_id, "restore", version)
                            .await
                    }
                };
                let restored = match result {
                    Ok(event) => event,
                    Err(error) if http_status(&error).is_some_and(|s| s.as_u16() == 409) => {
                        return Ok(("日程已变更，这张撤回卡已过期".into(), None, sent_pending));
                    }
                    Err(error) => return Err(error),
                };
                let refreshed = OutboundCard {
                    text: format!("↩️ 已撤回变更：{title}（撤回后状态：{}）", restored.status),
                    rows: vec![],
                };
                let sent_edit = self
                    .commit_card_edit(
                        channel,
                        &card,
                        &mut meta,
                        "restored",
                        restored.version,
                        refreshed,
                    )
                    .await?;
                info!(card_id = %card.card_id, event_id = %card.target_id, "0-token card restored");
                Ok((
                    "已撤回刚才的操作".to_string(),
                    None,
                    sent_pending || sent_edit,
                ))
            }
            "rs" => {
                if card.channel != channel.name()
                    || !matches!(
                        card.card_kind.as_str(),
                        "tentative_proposal" | "conflict_update"
                    )
                    || card.status != "open"
                {
                    return Ok(("这张待确认卡片已失效".to_string(), None, sent_pending));
                }
                let prompt = StoredChatReply {
                    channel: Some(channel.name().to_owned()),
                    chat_id: Some(card.chat_id.clone()),
                    text: "想改到什么时候？".into(),
                    messages: Vec::new(),
                    tracked_item_id: None,
                    briefing: None,
                    reschedule_prompt: true,
                    stopped_calendar_update: None,
                }
                .into_outbox(format!(
                    "outbox_reschedule_{}",
                    uuid::Uuid::now_v7().simple()
                ))?;
                let delivery_id = prompt.delivery_id.clone();
                self.store.queue_reschedule_prompt_for_update(
                    channel.name(),
                    &card.chat_id,
                    user_id,
                    &card.target_id,
                    card.target_version,
                    &prompt,
                    inbound_update_id,
                )?;
                if let Some(tx) = mailbox_tx {
                    let _ = tx.try_send(MainEvent::OutboxReady {
                        delivery_id: delivery_id.clone(),
                    });
                }
                Ok((
                    "直接在聊天框发新时间给我即可".to_string(),
                    Some(delivery_id),
                    sent_pending,
                ))
            }
            other => bail!("unsupported card action `{other}`"),
        }
    }
}

pub fn render_calendar_card_text(ev: &CalendarEvent, tz: &str, badge: &str) -> String {
    let time_line = if ev.all_day
        && let Ok((start_date, end_date)) = all_day_event_dates(ev, tz)
    {
        format!("🕒 {start_date} — {end_date}（全天）")
    } else {
        let start_str = format_ms_in_tz(ev.start_at_ms, tz);
        let end_str = format_ms_in_tz(ev.end_at_ms, tz);
        format!("🕒 {start_str} — {end_str}")
    };
    let mut lines = vec![format!("📅 {} · {}", ev.title, badge), time_line];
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
        if patch.start_date.is_some() || patch.end_date.is_some() {
            if let Ok((cur_start, cur_end)) = all_day_event_dates(current, tz) {
                lines.push(format!("原日期 {cur_start} — {cur_end}"));
                lines.push(format!(
                    "新日期 {} — {}",
                    patch
                        .start_date
                        .as_deref()
                        .unwrap_or(&cur_start.to_string()),
                    patch.end_date.as_deref().unwrap_or(&cur_end.to_string())
                ));
            }
        } else if patch.start_at_ms.is_some() || patch.end_at_ms.is_some() {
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

fn extract_all_day_date(raw: &str, assistant_tz: &str) -> Result<jiff::civil::Date> {
    let s = raw.trim();
    if let Ok(zoned) = s.parse::<jiff::Zoned>() {
        return Ok(zoned.date());
    }
    if let Ok(ts) = s.parse::<jiff::Timestamp>() {
        let tz = jiff::tz::TimeZone::get(assistant_tz).unwrap_or(jiff::tz::TimeZone::UTC);
        return Ok(ts.to_zoned(tz).date());
    }
    if let Ok(date) = s.parse::<jiff::civil::Date>() {
        return Ok(date);
    }
    if let Ok(dt) = s.replace(' ', "T").parse::<jiff::civil::DateTime>() {
        return Ok(dt.date());
    }
    bail!("invalid date/time for all-day event: {s}")
}

#[cfg(test)]
#[test]
fn all_day_dates_normalize_equivalent_numeric_and_utc_offsets() -> Result<()> {
    for value in [
        "2026-05-11T16:00:00Z",
        "2026-05-11T16:00:00+00:00",
        "2026-05-12T01:00:00+09:00",
    ] {
        assert_eq!(
            extract_all_day_date(value, "Asia/Shanghai")?,
            jiff::civil::date(2026, 5, 12),
            "{value}"
        );
    }
    assert_eq!(
        extract_all_day_date("2026-05-11", "Asia/Shanghai")?,
        jiff::civil::date(2026, 5, 11)
    );
    Ok(())
}

fn all_day_event_dates(
    current: &CalendarEvent,
    fallback_tz: &str,
) -> Result<(jiff::civil::Date, jiff::civil::Date)> {
    let ev_tz = jiff::tz::TimeZone::get(&current.timezone)
        .or_else(|_| jiff::tz::TimeZone::get(fallback_tz))
        .unwrap_or(jiff::tz::TimeZone::UTC);
    let cur_start = match current
        .start_date
        .as_deref()
        .and_then(|s| s.parse::<jiff::civil::Date>().ok())
    {
        Some(d) => d,
        None => jiff::Timestamp::from_millisecond(current.start_at_ms)?
            .to_zoned(ev_tz.clone())
            .date(),
    };
    let cur_end = match current
        .end_date
        .as_deref()
        .and_then(|s| s.parse::<jiff::civil::Date>().ok())
    {
        Some(d) => d,
        None => jiff::Timestamp::from_millisecond(current.end_at_ms)?
            .to_zoned(ev_tz)
            .date()
            .max(cur_start.tomorrow()?),
    };
    Ok((cur_start, cur_end))
}

fn build_conflict_patch(
    conflict: &ConflictUpdateItem,
    current: &CalendarEvent,
    tz: &str,
) -> Result<Option<PatchCalendarRequest>> {
    if current.status != "confirmed" {
        return Ok(None);
    }
    if conflict.cancel_event {
        return Ok(Some(PatchCalendarRequest {
            version: Some(current.version),
            status: Some("cancelled".to_owned()),
            ..Default::default()
        }));
    }
    let clean = |s: &Option<String>| {
        s.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let title = clean(&conflict.new_title);
    let location = clean(&conflict.new_location).map(Some);

    if current.all_day {
        let new_start = clean(&conflict.new_start_at_rfc3339)
            .map(|s| extract_all_day_date(&s, tz))
            .transpose()?;
        let new_end = clean(&conflict.new_end_at_rfc3339)
            .map(|s| extract_all_day_date(&s, tz))
            .transpose()?;
        let (start_date, end_date, start_at_ms, end_at_ms) =
            if new_start.is_some() || new_end.is_some() {
                let (cur_start, cur_end) = all_day_event_dates(current, tz)?;
                let span_days = cur_start.until(cur_end)?.get_days().max(1);
                let final_start = new_start.unwrap_or(cur_start);
                let mut final_end = match (new_start, new_end) {
                    (Some(s), None) => s.checked_add(jiff::ToSpan::days(span_days))?,
                    (_, Some(e)) => e,
                    (None, None) => cur_end,
                };
                anyhow::ensure!(final_end >= final_start, "结束日期早于开始日期");
                if final_end == final_start {
                    final_end = final_start.tomorrow()?;
                }
                let ev_tz = jiff::tz::TimeZone::get(&current.timezone)
                    .or_else(|_| jiff::tz::TimeZone::get(tz))
                    .unwrap_or(jiff::tz::TimeZone::UTC);
                let s_ms = final_start
                    .at(0, 0, 0, 0)
                    .to_zoned(ev_tz.clone())?
                    .timestamp()
                    .as_millisecond();
                let e_ms = final_end
                    .at(0, 0, 0, 0)
                    .to_zoned(ev_tz)?
                    .timestamp()
                    .as_millisecond();
                (
                    Some(final_start.to_string()),
                    Some(final_end.to_string()),
                    Some(s_ms),
                    Some(e_ms),
                )
            } else {
                (None, None, None, None)
            };
        if start_date.is_none() && end_date.is_none() && title.is_none() && location.is_none() {
            return Ok(None);
        }
        return Ok(Some(PatchCalendarRequest {
            version: Some(current.version),
            title,
            location,
            start_at_ms,
            end_at_ms,
            start_date,
            end_date,
            status: None,
            ..Default::default()
        }));
    }

    let (start, end) = crate::patrol::resolved_conflict_times(conflict, current, tz)?;
    if start.is_none() && end.is_none() && title.is_none() && location.is_none() {
        return Ok(None);
    }
    Ok(Some(PatchCalendarRequest {
        version: Some(current.version),
        title,
        location,
        start_at_ms: start,
        end_at_ms: end,
        status: None,
        ..Default::default()
    }))
}

pub const MAX_REPLY_MESSAGES_PER_TURN: usize = 5;

/// Splits a model reply into separate cross-channel message bubbles on standalone `---` lines
/// outside CommonMark fenced code blocks (`` ``` `` / `~~~`). Empty segments are skipped, and
/// any segments beyond `MAX_REPLY_MESSAGES_PER_TURN` are merged into the final bubble so
/// accidental divider spam cannot flood the user chat.
pub fn split_reply_messages(raw: &str) -> Vec<String> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let mut segments: Vec<String> = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();
    let mut open_fence: Option<(char, usize)> = None;

    let flush_current = |lines: &mut Vec<&str>, out: &mut Vec<String>| {
        if lines.is_empty() {
            return;
        }
        let joined = lines.join("\n");
        lines.clear();
        let trimmed = joined.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    };

    for line in raw.lines() {
        let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
        let is_indented_code = leading_spaces >= 4 || line.starts_with('\t');
        let stripped = if is_indented_code {
            ""
        } else {
            &line[leading_spaces..]
        };
        if let Some((fence_char, fence_len)) = open_fence {
            if !is_indented_code {
                let count = stripped.chars().take_while(|&c| c == fence_char).count();
                if count >= fence_len
                    && stripped[count * fence_char.len_utf8()..]
                        .trim_matches([' ', '\t', '\r'])
                        .is_empty()
                {
                    open_fence = None;
                }
            }
            current_lines.push(line);
            continue;
        }

        if !is_indented_code {
            let backticks = stripped.chars().take_while(|&c| c == '`').count();
            if backticks >= 3 && !stripped[backticks..].contains('`') {
                open_fence = Some(('`', backticks));
                current_lines.push(line);
                continue;
            }
            let tildes = stripped.chars().take_while(|&c| c == '~').count();
            if tildes >= 3 {
                open_fence = Some(('~', tildes));
                current_lines.push(line);
                continue;
            }
        }

        if !is_indented_code && stripped.trim_end_matches([' ', '\t', '\r']) == "---" {
            flush_current(&mut current_lines, &mut segments);
        } else {
            current_lines.push(line);
        }
    }
    flush_current(&mut current_lines, &mut segments);

    if segments.len() > MAX_REPLY_MESSAGES_PER_TURN {
        let overflow = segments
            .split_off(MAX_REPLY_MESSAGES_PER_TURN - 1)
            .join("\n\n");
        segments.push(overflow);
    }
    segments
}

#[cfg(test)]
mod reply_split_tests {
    use super::*;

    #[test]
    fn splits_standalone_delimiters_ignoring_code_fences_and_empty_parts() {
        assert!(split_reply_messages("   \n---\n  ---  \n").is_empty());
        assert_eq!(split_reply_messages("单条回复"), vec!["单条回复"]);
        assert_eq!(
            split_reply_messages("---\n第一条\n\n---\n\n---\n  第二条  \n---"),
            vec!["第一条", "第二条"]
        );

        let fenced = "\
给你配置片段：
```yaml
---
title: demo
---
```
---
~~~markdown
---
内部波浪围栏分割线
~~~
---
| 列A | 列B |
| --- | --- |
| 1   | 2   |";
        let parts = split_reply_messages(fenced);
        assert_eq!(parts.len(), 3);
        assert!(parts[0].contains("```yaml\n---\ntitle: demo\n---\n```"));
        assert!(parts[1].contains("~~~markdown\n---\n内部波浪围栏分割线\n~~~"));
        assert!(parts[2].contains("| --- | --- |"));

        // Inline triple-backtick span on one line must not leave an open fence.
        let inline = "命令示例 ```cargo test```\n---\n下一条";
        assert_eq!(
            split_reply_messages(inline),
            vec!["命令示例 ```cargo test```", "下一条"]
        );

        // CommonMark 4-space or tab-indented code blocks containing `---` must not split bubbles.
        let indented = "缩进代码：\n\n    ---\n    key: val\n\t---\n---\n第二气泡";
        assert_eq!(
            split_reply_messages(indented),
            vec!["缩进代码：\n\n    ---\n    key: val\n\t---", "第二气泡"]
        );
    }

    #[test]
    fn caps_maximum_bubbles_by_merging_overflow_into_last_bubble() {
        let raw = "一\n---\n二\n---\n三\n---\n四\n---\n五\n---\n六\n---\n七";
        let parts = split_reply_messages(raw);
        assert_eq!(parts.len(), MAX_REPLY_MESSAGES_PER_TURN);
        assert_eq!(parts, vec!["一", "二", "三", "四", "五\n\n六\n\n七"]);
    }
}
