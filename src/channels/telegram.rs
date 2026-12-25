pub mod html;
pub(crate) mod media;
mod pairing;
use media::FileRef;

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::channels::controls::{BOT_COMMANDS, is_local_command, private_command, split_command};
use crate::channels::{CardRouter, Channel, ChannelCapabilities, OutboundCard};
use crate::config::{AgentConfig, TelegramConfig};
use crate::mailbox::{MailboxSender, MainEvent};
use crate::store::{InboundUpdateRecord, KV_TG_OFFSET, Store, now_ms};

pub use pairing::confirm_pairing;

pub(crate) const TEXT_CHAR_LIMIT: usize = 4096;

/// Sanitizes `reqwest::Error` at the Telegram HTTP boundary so neither `Display` nor `Debug`
/// (`?err`) can EVER leak the `/bot<TELEGRAM_BOT_TOKEN>/...` request URL into logs!
#[derive(Debug, thiserror::Error)]
#[error("Telegram API `{method}` transport error: {sanitized}")]
pub struct TelegramTransportError {
    pub method: String,
    pub sanitized: String,
}

pub fn sanitize_telegram_error(
    method: &str,
    err: reqwest::Error,
    bot_token: Option<&str>,
) -> TelegramTransportError {
    let stripped = err.without_url();
    let mut msg = stripped.to_string();
    if let Some(tok) = bot_token.filter(|t| !t.is_empty()) {
        msg = msg.replace(tok, "<REDACTED_BOT_TOKEN>");
    }
    TelegramTransportError {
        method: method.to_string(),
        sanitized: msg,
    }
}

pub struct TelegramChannel {
    cfg: TelegramConfig,
    config_path: Option<PathBuf>,
    store: Store,
    http: reqwest::Client,
    bot_username: OnceCell<String>,
    dispatch_lock: tokio::sync::Mutex<()>,
}

#[derive(Debug, Deserialize)]
struct TgEnvelope<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
    error_code: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct TgSentMessage {
    message_id: i64,
}

#[derive(Deserialize)]
struct TgBot {
    username: String,
}

#[derive(Debug, Deserialize)]
struct TgUpdate {
    update_id: i64,
    #[serde(default)]
    message: Option<TgMessage>,
    #[serde(default)]
    callback_query: Option<TgCallbackQuery>,
}

#[derive(Debug, Deserialize)]
struct TgMessage {
    message_id: i64,
    #[serde(default)]
    from: Option<TgUser>,
    chat: TgChat,
    #[serde(default)]
    text: Option<String>,
    caption: Option<String>,
    forward_origin: Option<serde_json::Value>,
    media_group_id: Option<String>,
    #[serde(default)]
    photo: Vec<FileRef>,
    voice: Option<FileRef>,
    audio: Option<FileRef>,
    video: Option<FileRef>,
    video_note: Option<FileRef>,
    document: Option<FileRef>,
    #[serde(default)]
    sticker: Option<media::TgSticker>,
}

#[derive(Debug, Deserialize)]
struct TgCallbackQuery {
    id: String,
    from: TgUser,
    #[serde(default)]
    message: Option<TgCallbackMessage>,
    #[serde(default)]
    data: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TgCallbackMessage {
    chat: TgChat,
}

#[derive(Debug, Deserialize)]
struct TgUser {
    id: i64,
    #[serde(default)]
    is_bot: bool,
}

#[derive(Debug, Deserialize)]
struct TgChat {
    id: i64,
    #[serde(default, rename = "type")]
    kind: String,
}

impl TelegramChannel {
    pub(crate) fn resolve_default_chat(
        cfg: &TelegramConfig,
        first_allowed: impl FnOnce() -> Option<i64>,
    ) -> Option<String> {
        let cid = cfg.default_chat_id.trim();
        if !cid.is_empty() {
            return Some(cid.to_string());
        }
        first_allowed().map(|uid| uid.to_string())
    }

    pub fn new(cfg: TelegramConfig, store: Store) -> Self {
        let timeout = Duration::from_secs(cfg.poll_timeout_secs.saturating_add(15));
        let mut builder = reqwest::Client::builder().timeout(timeout);
        if reqwest::Url::parse(&cfg.api_base_url)
            .ok()
            .is_some_and(|u| matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
        {
            builder = builder.no_proxy();
        }
        let http = builder.build().unwrap_or_default();
        Self {
            cfg,
            config_path: None,
            store,
            http,
            bot_username: OnceCell::new(),
            dispatch_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    async fn prepare_inbound_update(
        &self,
        upd: TgUpdate,
        file: Option<&media::IncomingFile>,
        allowed_ids: &[i64],
        now: i64,
    ) -> Result<Option<InboundUpdateRecord>> {
        if let Some(cb) = upd.callback_query {
            if !allowed_ids.contains(&cb.from.id) {
                warn!(uid = cb.from.id, "dropped unauthorized Telegram callback");
                return Ok(None);
            }
            let Some(data) = cb.data.filter(|s| !s.trim().is_empty()) else {
                return Ok(None);
            };
            let chat_id = match cb.message {
                Some(message) => message.chat.id.to_string(),
                None => {
                    let card = match super::parse_card_callback(&data) {
                        Some(callback) => self.store.get_channel_card(&callback.card_id)?,
                        None => None,
                    };
                    card.map(|card| card.chat_id)
                        .or_else(|| self.default_chat_id())
                        .unwrap_or_default()
                }
            };
            return Ok(Some(InboundUpdateRecord {
                channel: "telegram".to_string(),
                update_id: upd.update_id,
                kind: "callback".to_string(),
                chat_id,
                user_id: cb.from.id.to_string(),
                callback_id: Some(cb.id),
                payload_text: data,
                status: "pending".to_string(),
                created_at_ms: now,
                updated_at_ms: now,
            }));
        }

        if let Some(msg) = upd.message {
            let command_text = msg
                .text
                .as_deref()
                .or(msg.caption.as_deref())
                .map(str::trim)
                .filter(|text| private_command(split_command(text).0).is_some());
            if let Some(file) = file
                && command_text.is_none()
            {
                let Some(user) = msg
                    .from
                    .filter(|u| !u.is_bot && allowed_ids.contains(&u.id))
                else {
                    return Ok(None);
                };
                return Ok(Some(InboundUpdateRecord {
                    channel: "telegram".into(),
                    update_id: upd.update_id,
                    kind: "message".into(),
                    chat_id: msg.chat.id.to_string(),
                    user_id: user.id.to_string(),
                    callback_id: None,
                    payload_text: file.authored_caption().to_owned(),
                    status: "pending".into(),
                    created_at_ms: now,
                    updated_at_ms: now,
                }));
            }
            let Some(user) = msg.from else {
                return Ok(None);
            };
            let Some(text) = command_text
                .or(msg.text.as_deref())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
            else {
                return Ok(None);
            };
            let (command, args) = split_command(&text);
            let pair = command.split('@').next() == Some("/pair");
            let private = private_command(command).is_some();
            if pair && (msg.chat.kind != "private" || user.is_bot || self.config_path.is_none()) {
                return Ok(None);
            }
            if private
                && (msg.chat.kind != "private" || user.is_bot || msg.forward_origin.is_some())
            {
                return Ok(None);
            }
            if !(pair && args.is_empty()) && !allowed_ids.contains(&user.id) {
                debug!(
                    uid = user.id,
                    msg_id = msg.message_id,
                    "dropped unauthorized Telegram message"
                );
                return Ok(None);
            }
            let Some(text) = self.normalize_command(text).await? else {
                return Ok(None);
            };
            return Ok(Some(InboundUpdateRecord {
                channel: "telegram".to_string(),
                update_id: upd.update_id,
                kind: if text == "/pair" {
                    "private_pair"
                } else if private {
                    "private_command"
                } else {
                    "message"
                }
                .into(),
                chat_id: msg.chat.id.to_string(),
                user_id: user.id.to_string(),
                callback_id: None,
                payload_text: text,
                status: "pending".to_string(),
                created_at_ms: now,
                updated_at_ms: now,
            }));
        }

        Ok(None)
    }

    fn live_telegram_config(&self) -> Result<TelegramConfig> {
        match &self.config_path {
            Some(path) => AgentConfig::load(Some(path))
                .map(|cfg| cfg.channels.telegram)
                .map_err(|_| {
                    anyhow!(
                        "could not reload Telegram config from {}",
                        path.display()
                    )
                }),
            None => Ok(self.cfg.clone()),
        }
    }

    fn allowed_user_ids(&self) -> Result<Vec<i64>> {
        self.live_telegram_config().map(|cfg| cfg.allowed_user_ids)
    }

    pub fn is_ready(&self) -> bool {
        self.cfg.enabled
            && self
                .cfg
                .bot_token
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
    }

    fn endpoint(&self, method: &str) -> Result<String> {
        if !self.cfg.enabled {
            bail!("TelegramChannel is disabled (`channels.telegram.enabled = false`)");
        }
        let token = self
            .cfg
            .bot_token
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| anyhow!("TELEGRAM_BOT_TOKEN is not configured"))?;
        Ok(format!(
            "{}/bot{token}/{method}",
            self.cfg.api_base_url.trim_end_matches('/')
        ))
    }

    /// Single sanitized Telegram HTTP boundary: strips URLs and tokens from ALL errors.
    async fn post_tg_api<T: DeserializeOwned>(
        &self,
        method: &str,
        payload: &serde_json::Value,
    ) -> Result<TgEnvelope<T>> {
        let url = self.endpoint(method)?;
        let secret = self.cfg.bot_token.as_deref();
        let resp = self
            .http
            .post(&url)
            .json(payload)
            .send()
            .await
            .map_err(|e| sanitize_telegram_error(method, e, secret))?;

        let bytes = resp
            .bytes()
            .await
            .map_err(|e| sanitize_telegram_error(method, e, secret))?;

        serde_json::from_slice::<TgEnvelope<T>>(&bytes).map_err(|e| {
            let mut preview = String::from_utf8_lossy(&bytes).into_owned();
            if let Some(tok) = secret.filter(|t| !t.is_empty()) {
                preview = preview.replace(tok, "<REDACTED_BOT_TOKEN>");
            }
            let preview = crate::reliability::utf8::truncate_grapheme_bytes(&preview, 256, "…");
            anyhow!("Telegram `{method}` JSON decode error ({e}): {preview}")
        })
    }

    async fn send_text_parts(
        &self,
        chat_id: &str,
        text: &str,
        delivery: Option<&str>,
        silent: bool,
    ) -> Result<String> {
        self.send_text_sequence(chat_id, std::iter::once(text), delivery, silent)
            .await
    }

    async fn send_text_sequence<'a>(
        &self,
        chat_id: &str,
        texts: impl Iterator<Item = &'a str> + Send,
        delivery: Option<&str>,
        silent: bool,
    ) -> Result<String> {
        let sent = match delivery {
            Some(id) => self.store.outbox_text_parts_sent(id)?,
            None => 0,
        };
        let rendered_parts: Vec<String> = texts
            .flat_map(|bubble| {
                let converted = html::markdown_to_telegram_html(bubble);
                html::split_telegram_html_parts(&converted, TEXT_CHAR_LIMIT)
            })
            .filter(|part| !html::strip_telegram_html_tags(part).trim().is_empty())
            .collect();
        let mut last_id = String::new();
        for (index, part) in rendered_parts.iter().enumerate().skip(sent) {
            let mut env = self
                .post_message(
                    serde_json::json!({
                        "chat_id": chat_id,
                        "text": part,
                        "parse_mode": "HTML",
                        "disable_web_page_preview": true,
                    }),
                    silent,
                )
                .await?;
            if !env.ok
                && env
                    .description
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains("can't parse entities"))
            {
                warn!(
                    chat_id,
                    desc = ?env.description,
                    "Telegram rejected HTML entities; falling back to plain text for message part"
                );
                let plain_fallback = crate::reliability::utf8::truncate_grapheme_chars(
                    &html::strip_telegram_html_tags(part),
                    TEXT_CHAR_LIMIT,
                    "…",
                );
                env = self
                    .post_message(
                        serde_json::json!({
                            "chat_id": chat_id,
                            "text": plain_fallback,
                            "disable_web_page_preview": true,
                        }),
                        silent,
                    )
                    .await?;
            }
            if !env.ok {
                bail!(
                    "Telegram sendMessage failed: {}",
                    env.description.unwrap_or_default()
                );
            }
            last_id = env
                .result
                .ok_or_else(|| anyhow!("Telegram sendMessage omitted message_id"))?
                .message_id
                .to_string();
            // A lost response or a crash before this write can leave an accepted part
            // unconfirmed. Recovery retries that part because sendMessage has no idempotency key.
            if let Some(id) = delivery {
                self.store.mark_outbox_text_part(id, index)?;
            }
        }
        Ok(last_id)
    }

    fn dnd_active(&self, chat_id: &str) -> Result<bool> {
        Ok(self
            .store
            .telegram_dnd_until(chat_id)?
            .is_some_and(|until| until > now_ms()))
    }

    async fn post_message(
        &self,
        mut payload: serde_json::Value,
        silent: bool,
    ) -> Result<TgEnvelope<TgSentMessage>> {
        if silent {
            payload["disable_notification"] = serde_json::Value::Bool(true);
        }
        self.post_tg_api("sendMessage", &payload).await
    }

    async fn send_card_with_notification(
        &self,
        chat_id: &str,
        card: &OutboundCard,
        silent: bool,
    ) -> Result<String> {
        let safe_text =
            crate::reliability::utf8::truncate_grapheme_chars(&card.text, TEXT_CHAR_LIMIT, "…");
        let env = self
            .post_message(
                serde_json::json!({
                    "chat_id": chat_id,
                    "text": safe_text,
                    "disable_web_page_preview": true,
                    "reply_markup": Self::build_reply_markup(card),
                }),
                silent,
            )
            .await?;
        if !env.ok {
            bail!(
                "Telegram send_card failed: {}",
                env.description.unwrap_or_default()
            );
        }
        Ok(env
            .result
            .map(|m| m.message_id.to_string())
            .unwrap_or_default())
    }

    async fn register_commands(&self) {
        let commands = BOT_COMMANDS
            .iter()
            .map(
                |spec| serde_json::json!({ "command": spec.name, "description": spec.description }),
            )
            .collect::<Vec<_>>();
        let payload = serde_json::json!({
            "commands": commands,
            "scope": {"type": "all_private_chats"},
        });
        loop {
            if self
                .post_tg_api::<bool>("setMyCommands", &payload)
                .await
                .is_ok_and(|env| env.ok && env.result == Some(true))
            {
                return;
            }
            warn!("could not register Telegram commands; retrying in 30s");
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    }

    /// A read-only identity check. Does not register commands or consume updates.
    pub(crate) async fn bot_username(&self) -> Result<&str> {
        let username = self
            .bot_username
            .get_or_try_init(|| async {
                let env = tokio::time::timeout(
                    Duration::from_secs(3),
                    self.post_tg_api::<TgBot>("getMe", &serde_json::json!({})),
                )
                .await??;
                env.result
                    .filter(|_| env.ok)
                    .map(|bot| bot.username)
                    .ok_or_else(|| anyhow!("Telegram getMe omitted bot username"))
            })
            .await?;
        Ok(username)
    }

    async fn normalize_command(&self, text: String) -> Result<Option<String>> {
        let (command, args) = split_command(&text);
        let Some((name, target)) = command.split_once('@').filter(|(name, _)| {
            name.strip_prefix('/').is_some_and(|name| {
                (1..=32).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
        }) else {
            return Ok(Some(text));
        };
        if target.is_empty() {
            return Ok(None);
        }
        let username = self.bot_username().await?;
        if !target.eq_ignore_ascii_case(username) {
            return Ok(None);
        }
        if !is_local_command(name) {
            return Ok(Some(text));
        }
        Ok(Some(if args.is_empty() {
            name.to_owned()
        } else {
            format!("{name} {args}")
        }))
    }

    async fn answer_callback_query(&self, callback_id: &str, toast: &str) -> Result<()> {
        // Telegram Bot API strictly enforces <= 200 characters on `answerCallbackQuery.text`.
        let bounded_toast = crate::reliability::utf8::truncate_grapheme_chars(toast, 200, "…");
        let _: TgEnvelope<serde_json::Value> = self
            .post_tg_api(
                "answerCallbackQuery",
                &serde_json::json!({
                    "callback_query_id": callback_id,
                    "text": bounded_toast,
                    "show_alert": false,
                }),
            )
            .await?;
        Ok(())
    }

    fn build_reply_markup(card: &OutboundCard) -> serde_json::Value {
        let inline_keyboard: Vec<Vec<serde_json::Value>> = card
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|btn| {
                        serde_json::json!({
                            "text": btn.label,
                            "callback_data": btn.callback_data,
                        })
                    })
                    .collect()
            })
            .collect();
        serde_json::json!({ "inline_keyboard": inline_keyboard })
    }

    async fn dispatch_durable_inbound(
        &self,
        rec: &InboundUpdateRecord,
        mailbox_tx: &MailboxSender,
        card_router: &CardRouter,
    ) -> Result<()> {
        if rec.kind == "private_pair" {
            if self.issue_pairing_code(rec).await.is_ok() {
                self.store
                    .mark_inbound_update_status("telegram", rec.update_id, "done")?;
            } else {
                // The same code can be retried even if Telegram processed a lost response.
                warn!(
                    update_id = rec.update_id,
                    "Telegram pairing delivery not confirmed; will retry"
                );
                self.store
                    .fail_inbound_attempt("telegram", rec.update_id, 6)?;
            }
            return Ok(());
        }
        let allowed_ids = self.allowed_user_ids()?;
        if !rec
            .user_id
            .parse()
            .is_ok_and(|uid| allowed_ids.contains(&uid))
        {
            self.store
                .mark_inbound_update_status("telegram", rec.update_id, "failed")?;
            return Ok(());
        }
        if rec.kind == "callback" {
            if let Some(receipt) = self
                .store
                .inbound_callback_receipt("telegram", rec.update_id)?
            {
                if let Some(cb_id) = rec.callback_id.as_deref() {
                    let _ = self.answer_callback_query(cb_id, &receipt).await;
                }
                return Ok(());
            }
            match card_router
                .handle_callback_for_update(
                    self,
                    &rec.user_id,
                    &rec.payload_text,
                    mailbox_tx,
                    Some(rec.update_id),
                )
                .await
            {
                Ok(toast) => {
                    self.store
                        .complete_inbound_callback("telegram", rec.update_id, &toast)?;
                    if let Some(cb_id) = rec.callback_id.as_deref() {
                        let _ = self.answer_callback_query(cb_id, &toast).await;
                    }
                }
                Err(err) => {
                    error!(
                        update_id = rec.update_id,
                        ?err,
                        "CardRouter callback failed"
                    );
                    self.store
                        .fail_inbound_attempt("telegram", rec.update_id, 6)?;
                    if let Some(cb_id) = rec.callback_id.as_deref() {
                        let _ = self
                            .answer_callback_query(cb_id, &format!("操作失败: {err}"))
                            .await;
                    }
                }
            }
        } else {
            if self.store.inbound_update_status("telegram", rec.update_id)?.as_deref() == Some("done") {
                let outbox_id = format!("outbox_reply_telegram_{}", rec.update_id);
                if self.store.is_outbox_pending(&outbox_id)? {
                    let _ = mailbox_tx
                        .send(MainEvent::OutboxReady {
                            delivery_id: outbox_id,
                        })
                        .await;
                }
                return Ok(());
            }
            let name = split_command(&rec.payload_text).0;
            if !is_local_command(name) && private_command(name).is_none() {
                self.store
                    .bind_inbound_reschedule("telegram", rec.update_id)?;
            }
            if let Err(err) = mailbox_tx
                .send(MainEvent::UserChat {
                    channel: "telegram".to_string(),
                    chat_id: rec.chat_id.clone(),
                    user_id: rec.user_id.clone(),
                    text: rec.payload_text.clone(),
                    inbound_update_id: Some(rec.update_id),
                })
                .await
            {
                let _ = self
                    .store
                    .release_inbound_update_claim("telegram", rec.update_id);
                return Err(err);
            }
        }
        Ok(())
    }

    /// Re-delivers or executes an inbound update idempotently, reusing any persisted receipt
    /// (`outbound_deliveries` or `callback_receipt`) when `update_id` was already completed.
    pub async fn redeliver_or_recover_inbound(
        &self,
        rec: &InboundUpdateRecord,
        mailbox_tx: &MailboxSender,
        card_router: &CardRouter,
    ) -> Result<Option<String>> {
        self.store.enqueue_inbound_update(rec)?;
        if rec.kind == "callback"
            && let Some(receipt) = self
                .store
                .inbound_callback_receipt("telegram", rec.update_id)?
        {
            if let Some(cb_id) = rec.callback_id.as_deref() {
                let _ = self.answer_callback_query(cb_id, &receipt).await;
            }
            return Ok(Some(receipt));
        }
        if rec.kind != "callback"
            && self
                .store
                .inbound_update_status("telegram", rec.update_id)?
                .as_deref()
                == Some("done")
        {
            let outbox_id = format!("outbox_reply_telegram_{}", rec.update_id);
            if self.store.is_outbox_pending(&outbox_id)? {
                mailbox_tx
                    .send(MainEvent::OutboxReady {
                        delivery_id: outbox_id.clone(),
                    })
                    .await?;
            }
            return Ok(self
                .store
                .get_outbound_delivery(&outbox_id)?
                .map(|d| d.payload_json));
        }
        self.recover_pending_inbound(mailbox_tx, card_router).await?;
        if rec.kind == "callback" {
            Ok(self
                .store
                .inbound_callback_receipt("telegram", rec.update_id)?)
        } else {
            let outbox_id = format!("outbox_reply_telegram_{}", rec.update_id);
            Ok(self
                .store
                .get_outbound_delivery(&outbox_id)?
                .map(|d| d.payload_json))
        }
    }

    pub async fn recover_pending_inbound(
        &self,
        mailbox_tx: &MailboxSender,
        card_router: &CardRouter,
    ) -> Result<usize> {
        let _dispatch = self.dispatch_lock.lock().await;
        let mut dispatched = 0usize;
        loop {
            let claimed = self.store.claim_unclaimed_inbound_updates("telegram")?;
            if claimed.is_empty() {
                return Ok(dispatched);
            }
            let mut dispatch_error = None;
            for rec in claimed {
                match self
                    .dispatch_durable_inbound(&rec, mailbox_tx, card_router)
                    .await
                {
                    Ok(()) => dispatched += 1,
                    Err(err) => {
                        self.store
                            .release_inbound_update_claim("telegram", rec.update_id)?;
                        dispatch_error.get_or_insert(err);
                    }
                }
            }
            if let Some(err) = dispatch_error {
                return Err(err);
            }
        }
    }
}

#[async_trait]
impl Channel for TelegramChannel {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            native_buttons: true,
            editable_cards: true,
            typing_indicator: true,
        }
    }

    fn is_enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn is_user_authorized(&self, user_id: &str) -> Result<bool> {
        let allowed = self.allowed_user_ids()?;
        Ok(user_id
            .trim()
            .parse::<i64>()
            .is_ok_and(|uid| allowed.contains(&uid)))
    }

    fn default_chat_id(&self) -> Option<String> {
        let cfg = self
            .live_telegram_config()
            .unwrap_or_else(|_| self.cfg.clone());
        Self::resolve_default_chat(&cfg, || {
            cfg.allowed_user_ids.iter().copied().find(|&uid| uid > 0)
        })
    }

    async fn keep_typing(&self, chat_id: &str) -> Infallible {
        let payload = serde_json::json!({ "chat_id": chat_id, "action": "typing" });
        let period = Duration::from_secs(4);
        let mut refresh = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let action = self.post_tg_api::<bool>("sendChatAction", &payload);
            if !matches!(tokio::time::timeout(Duration::from_secs(3), action).await,
                Ok(Ok(env)) if env.ok && env.result == Some(true))
            {
                debug!(chat_id, "Telegram typing update failed");
            }
            refresh.tick().await;
        }
    }

    async fn attachments(
        &self,
        id: i64,
        policy: &crate::tools::WorkspacePolicy,
    ) -> Result<Vec<super::attachments::Attachment>> {
        self.load_attachments(id, policy).await
    }

    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        self.send_text_parts(chat_id, text, None, false).await
    }

    async fn send_outbox_text(&self, chat_id: &str, text: &str, delivery_id: &str) -> Result<()> {
        self.send_text_parts(chat_id, text, Some(delivery_id), false)
            .await?;
        Ok(())
    }

    async fn send_outbox_texts(
        &self,
        _store: &Store,
        chat_id: &str,
        texts: &[String],
        delivery_id: &str,
    ) -> Result<()> {
        self.send_text_sequence(
            chat_id,
            texts.iter().map(String::as_str),
            Some(delivery_id),
            false,
        )
        .await?;
        Ok(())
    }

    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        self.send_card_with_notification(chat_id, card, false).await
    }

    async fn send_proactive_text(&self, chat_id: &str, text: &str) -> Result<String> {
        self.send_text_parts(chat_id, text, None, self.dnd_active(chat_id)?)
            .await
    }

    async fn send_proactive_outbox_text(
        &self,
        chat_id: &str,
        text: &str,
        delivery_id: &str,
    ) -> Result<()> {
        self.send_text_parts(chat_id, text, Some(delivery_id), self.dnd_active(chat_id)?)
            .await?;
        Ok(())
    }

    async fn send_proactive_outbox_texts(
        &self,
        _store: &Store,
        chat_id: &str,
        texts: &[String],
        delivery_id: &str,
    ) -> Result<()> {
        self.send_text_sequence(
            chat_id,
            texts.iter().map(String::as_str),
            Some(delivery_id),
            self.dnd_active(chat_id)?,
        )
        .await?;
        Ok(())
    }

    async fn send_proactive_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        self.send_card_with_notification(chat_id, card, self.dnd_active(chat_id)?)
            .await
    }

    async fn edit_card(&self, chat_id: &str, message_id: &str, card: &OutboundCard) -> Result<()> {
        let msg_id_num = message_id.parse::<i64>()?;
        let safe_text =
            crate::reliability::utf8::truncate_grapheme_chars(&card.text, TEXT_CHAR_LIMIT, "…");
        let env: TgEnvelope<serde_json::Value> = self
            .post_tg_api(
                "editMessageText",
                &serde_json::json!({
                    "chat_id": chat_id,
                    "message_id": msg_id_num,
                    "text": safe_text,
                    "disable_web_page_preview": true,
                    "reply_markup": Self::build_reply_markup(card),
                }),
            )
            .await?;
        if !env.ok {
            let desc = env.description.unwrap_or_default();
            if !desc.contains("message is not modified") {
                bail!("Telegram editMessageText failed: {desc}");
            }
        }
        Ok(())
    }

    async fn run_inbound_loop(
        self: Arc<Self>,
        mailbox_tx: MailboxSender,
        card_router: Arc<CardRouter>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        if !self.is_ready() {
            info!(
                "TelegramChannel disabled or missing TELEGRAM_BOT_TOKEN; skipping inbound poller"
            );
            return Ok(());
        }

        // Long polling stays independent of mailbox backpressure and slow callbacks.
        self.store.reset_inbound_update_claims("telegram")?;
        let recovery_stop = shutdown.child_token();
        let _recovery_guard = recovery_stop.clone().drop_guard();
        {
            let ch = Arc::clone(&self);
            let stop = recovery_stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = stop.cancelled() => {}
                    _ = ch.register_commands() => {}
                }
            });
        }
        {
            let ch = Arc::clone(&self);
            let tx = mailbox_tx.clone();
            let router = Arc::clone(&card_router);
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(1));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        _ = recovery_stop.cancelled() => return,
                        _ = ch.store.inbound_advanced() => {}
                        _ = ticker.tick() => {}
                    }
                    tokio::select! {
                        _ = recovery_stop.cancelled() => return,
                        result = ch.recover_pending_inbound(&tx, &router) => {
                            if let Err(err) = result {
                                warn!(?err, "Telegram inbound recovery failed");
                            }
                        }
                    }
                }
            });
        }

        let mut offset: i64 = self
            .store
            .get_kv(KV_TG_OFFSET)
            .ok()
            .flatten()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);

        info!(offset, "TelegramChannel long-polling started");
        let mut tracker = PollConflictTracker::default();

        loop {
            if shutdown.is_cancelled() {
                info!("TelegramChannel shutting down cleanly");
                return Ok(());
            }

            let poll_payload = serde_json::json!({
                "offset": offset,
                "timeout": self.cfg.poll_timeout_secs,
                "allowed_updates": ["message", "callback_query"],
            });
            let poll_fut = self.post_tg_api::<Vec<serde_json::Value>>("getUpdates", &poll_payload);

            let env = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                r = poll_fut => match r {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(error = %err, "Telegram getUpdates transient error; retrying in 3s");
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => return Ok(()),
                            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                        }
                        continue;
                    }
                },
            };

            let Some(mut updates) = env.result else {
                if let Some(kind) = classify_get_updates_conflict(env.error_code, env.description.as_deref()) {
                    let (delay, should_log_error) = tracker.record_conflict(std::time::Instant::now());
                    if should_log_error {
                        match kind {
                            GetUpdatesConflict::OtherPoller => error!(
                                error_code = ?env.error_code,
                                desc = ?env.description,
                                retry_in_secs = delay.as_secs(),
                                "Telegram Bot 正被另一个实例或进程轮询 (HTTP 409 Conflict)；每个 aumn-agent 实例需要独立的 Bot Token"
                            ),
                            GetUpdatesConflict::ActiveWebhook => error!(
                                error_code = ?env.error_code,
                                desc = ?env.description,
                                retry_in_secs = delay.as_secs(),
                                "Telegram Bot 已启用 Webhook (HTTP 409 Conflict)，无法进行 getUpdates 长轮询；请先移除 Webhook 或更换独立的 Bot Token"
                            ),
                        }
                    } else {
                        debug!(
                            error_code = ?env.error_code,
                            desc = ?env.description,
                            retry_in_secs = delay.as_secs(),
                            "Telegram getUpdates 409 conflict persists; backing off"
                        );
                    }
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                } else {
                    tracker.reset();
                    warn!(error_code = ?env.error_code, desc = ?env.description, "Telegram getUpdates non-ok");
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                    }
                }
                continue;
            };
            tracker.reset();

            if updates.is_empty() {
                if self.cfg.poll_timeout_secs == 0 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                continue;
            }

            // Preserve ordering even if a proxy delivers an unsorted batch.
            updates.sort_unstable_by_key(|raw| {
                raw.get("update_id").and_then(serde_json::Value::as_i64)
            });
            let allowed_ids = match self.allowed_user_ids() {
                Ok(ids) => ids,
                Err(err) => {
                    warn!(%err, "Telegram allowlist unavailable; retrying in 3s");
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }
            };
            let mut batch_records: Vec<InboundUpdateRecord> = Vec::new();
            let mut files = std::collections::BTreeMap::new();
            let mut next_offset = offset;

            for raw_upd in updates {
                let Some(upd_id) = raw_upd.get("update_id").and_then(serde_json::Value::as_i64)
                else {
                    warn!("skipping Telegram update missing integer update_id");
                    continue;
                };
                if upd_id < offset {
                    continue;
                }
                let candidate_next = upd_id.saturating_add(1);
                let mut err_msg_opt = None;
                let upd = match serde_json::from_value::<TgUpdate>(raw_upd) {
                    Ok(upd) => Some(upd),
                    Err(err) => {
                        let mut msg = err.to_string();
                        if let Some(tok) = self.cfg.bot_token.as_deref().filter(|t| !t.is_empty()) {
                            msg = msg.replace(tok, "<REDACTED_BOT_TOKEN>");
                        }
                        err_msg_opt = Some(msg);
                        None
                    }
                };
                let Some(upd) = upd else {
                    warn!(
                        update_id = upd_id,
                        error = %err_msg_opt.unwrap_or_default(),
                        "skipping malformed Telegram update to prevent head-of-line queue deadlock"
                    );
                    next_offset = next_offset.max(candidate_next);
                    continue;
                };
                let now = now_ms();
                let file = upd.message.as_ref().and_then(TgMessage::attachment);
                match self
                    .prepare_inbound_update(upd, file.as_ref(), &allowed_ids, now)
                    .await
                {
                    Ok(Some(rec)) => {
                        if let Some(file) = file
                            && rec.kind == "message"
                        {
                            files.insert(rec.update_id, file);
                        }
                        batch_records.push(rec);
                        next_offset = next_offset.max(candidate_next);
                    }
                    Ok(None) => {
                        next_offset = next_offset.max(candidate_next);
                    }
                    Err(err) => {
                        warn!(
                            update_id = upd_id,
                            %err,
                            "holding Telegram offset after transient getMe error"
                        );
                        break;
                    }
                }
            }

            for delivery_id in
                self.store
                    .stage_telegram_media(&batch_records, next_offset, &files)?
            {
                // The outbox recovery loop picks this up even if the mailbox is full.
                let _ = mailbox_tx.try_send(MainEvent::OutboxReady { delivery_id });
            }
            if next_offset == offset {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            offset = next_offset;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GetUpdatesConflict {
    OtherPoller,
    ActiveWebhook,
}

fn classify_get_updates_conflict(
    error_code: Option<u16>,
    description: Option<&str>,
) -> Option<GetUpdatesConflict> {
    let desc_lower = description.unwrap_or_default().to_ascii_lowercase();
    let is_409 = error_code == Some(409) || desc_lower.contains("conflict:");
    if !is_409 {
        return None;
    }
    if desc_lower.contains("webhook") {
        Some(GetUpdatesConflict::ActiveWebhook)
    } else {
        Some(GetUpdatesConflict::OtherPoller)
    }
}

#[derive(Debug, Default)]
struct PollConflictTracker {
    consecutive: u32,
    last_logged_at: Option<std::time::Instant>,
}

impl PollConflictTracker {
    const LOG_COOLDOWN: Duration = Duration::from_secs(10 * 60);
    const BACKOFF_STEPS_SECS: [u64; 5] = [3, 6, 12, 30, 60];

    fn record_conflict(&mut self, now: std::time::Instant) -> (Duration, bool) {
        let idx = (self.consecutive as usize).min(Self::BACKOFF_STEPS_SECS.len() - 1);
        let delay = Duration::from_secs(Self::BACKOFF_STEPS_SECS[idx]);
        self.consecutive = self.consecutive.saturating_add(1);
        // Log error! once consecutive conflicts reach 2 (avoiding transient restart overlap noise)
        // and rate-limit subsequent error! logs to once per 10 minutes.
        let should_log = if self.consecutive < 2 {
            false
        } else {
            match self.last_logged_at {
                None => {
                    self.last_logged_at = Some(now);
                    true
                }
                Some(prev) if now.saturating_duration_since(prev) >= Self::LOG_COOLDOWN => {
                    self.last_logged_at = Some(now);
                    true
                }
                Some(_) => false,
            }
        };
        (delay, should_log)
    }

    fn reset(&mut self) {
        self.consecutive = 0;
        self.last_logged_at = None;
    }
}

#[cfg(test)]
mod conflict_tests {
    use super::*;

    #[test]
    fn classify_conflict_distinguishes_poller_webhook_and_non_conflict() {
        assert_eq!(
            classify_get_updates_conflict(
                Some(409),
                Some("Conflict: terminated by other getUpdates request; make sure that only one bot instance is running")
            ),
            Some(GetUpdatesConflict::OtherPoller)
        );
        assert_eq!(
            classify_get_updates_conflict(
                Some(409),
                Some("Conflict: can't use getUpdates method while webhook is active; use deleteWebhook to delete the webhook first")
            ),
            Some(GetUpdatesConflict::ActiveWebhook)
        );
        assert_eq!(
            classify_get_updates_conflict(Some(502), Some("Bad Gateway")),
            None
        );
    }

    #[test]
    fn conflict_tracker_escalates_backoff_to_60s_and_rate_limits_error_logs() {
        let mut tracker = PollConflictTracker::default();
        let t0 = std::time::Instant::now();

        // 1st conflict: transient overlap tolerance (3s, no error! yet)
        let (d1, log1) = tracker.record_conflict(t0);
        assert_eq!(d1, Duration::from_secs(3));
        assert!(!log1);

        // 2nd consecutive conflict: 6s backoff, emits error!
        let (d2, log2) = tracker.record_conflict(t0 + Duration::from_secs(3));
        assert_eq!(d2, Duration::from_secs(6));
        assert!(log2);

        // 3rd, 4th, 5th, 6th: escalates 12s -> 30s -> 60s -> 60s, suppressed within 10m cooldown
        let (d3, log3) = tracker.record_conflict(t0 + Duration::from_secs(9));
        assert_eq!(d3, Duration::from_secs(12));
        assert!(!log3);

        let (d4, log4) = tracker.record_conflict(t0 + Duration::from_secs(21));
        assert_eq!(d4, Duration::from_secs(30));
        assert!(!log4);

        let (d5, log5) = tracker.record_conflict(t0 + Duration::from_secs(51));
        assert_eq!(d5, Duration::from_secs(60));
        assert!(!log5);

        let (d6, log6) = tracker.record_conflict(t0 + Duration::from_secs(111));
        assert_eq!(d6, Duration::from_secs(60));
        assert!(!log6);

        // After 10 minutes since first logged error, emits error! again
        let (d7, log7) = tracker.record_conflict(t0 + Duration::from_secs(3 + 600));
        assert_eq!(d7, Duration::from_secs(60));
        assert!(log7);

        // Reset restores initial backoff and log state
        tracker.reset();
        let (d_after, log_after) = tracker.record_conflict(t0 + Duration::from_secs(700));
        assert_eq!(d_after, Duration::from_secs(3));
        assert!(!log_after);
    }

    #[tokio::test]
    async fn inbound_loop_survives_mock_409_conflict_and_recovers_when_cleared() -> Result<()> {
        use axum::{Json, Router, routing::post};
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let app = Router::new()
            .route(
                "/bottest_tok/getMe",
                post(|| async { Json(json!({ "ok": true, "result": { "username": "bot" } })) }),
            )
            .route(
                "/bottest_tok/setMyCommands",
                post(|| async { Json(json!({ "ok": true, "result": true })) }),
            )
            .route(
                "/bottest_tok/getUpdates",
                post(move || {
                    let c = Arc::clone(&calls_ref);
                    async move {
                        let n = c.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({
                                "ok": false,
                                "error_code": 409,
                                "description": "Conflict: terminated by other getUpdates request"
                            }))
                        } else {
                            Json(json!({
                                "ok": true,
                                "result": [{
                                    "update_id": 42,
                                    "message": {
                                        "message_id": 1,
                                        "from": { "id": 1001, "is_bot": false },
                                        "chat": { "id": 1001, "type": "private" },
                                        "text": "hello after conflict"
                                    }
                                }]
                            }))
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let store = Store::open_in_memory()?;
        let cfg = TelegramConfig {
            enabled: true,
            api_base_url: base_url,
            bot_token: Some("test_tok".into()),
            allowed_user_ids: vec![1001],
            default_chat_id: "1001".into(),
            poll_timeout_secs: 0,
        };
        let tg = Arc::new(TelegramChannel::new(cfg, store.clone()));
        let cal = crate::cal_client::CalClient::new(&AgentConfig::default().cal)?;
        let router = Arc::new(CardRouter::new(store, cal, "UTC"));
        let (tx, mut rx) = crate::mailbox::MainMailbox::channel(8);
        let shutdown = CancellationToken::new();
        let poller = tokio::spawn(tg.run_inbound_loop(tx, router, shutdown.clone()));

        let ev = tokio::time::timeout(Duration::from_secs(6), rx.recv())
            .await?
            .expect("expected update after 409 recovery");
        assert!(matches!(
            ev,
            MainEvent::UserChat { text, .. } if text == "hello after conflict"
        ));
        assert!(calls.load(Ordering::SeqCst) >= 2);
        shutdown.cancel();
        poller.await??;
        Ok(())
    }
}
