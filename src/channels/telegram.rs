use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::channels::{CardRouter, Channel, OutboundCard};
use crate::config::TelegramConfig;
use crate::mailbox::{MailboxSender, MainEvent};
use crate::store::{InboundUpdateRecord, Store, now_ms};

const KV_TG_OFFSET: &str = "telegram.update_offset";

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
    store: Store,
    http: reqwest::Client,
    dispatch_lock: tokio::sync::Mutex<()>,
}

#[derive(Debug, Deserialize)]
struct TgEnvelope<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TgSentMessage {
    message_id: i64,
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
}

#[derive(Debug, Deserialize)]
struct TgChat {
    id: i64,
}

impl TelegramChannel {
    pub fn new(cfg: TelegramConfig, store: Store) -> Self {
        let timeout = Duration::from_secs(cfg.poll_timeout_secs.saturating_add(15));
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_default();
        Self {
            cfg,
            store,
            http,
            dispatch_lock: tokio::sync::Mutex::new(()),
        }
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
            preview.truncate(preview.floor_char_boundary(256));
            anyhow!("Telegram `{method}` JSON decode error ({e}): {preview}")
        })
    }

    async fn send_text_parts(
        &self,
        chat_id: &str,
        text: &str,
        delivery: Option<&str>,
    ) -> Result<String> {
        let sent = match delivery {
            Some(id) => self.store.outbox_text_parts_sent(id)?,
            None => 0,
        };
        let mut last_id = String::new();
        let mut rest = text;
        let mut index = 0;
        while !rest.is_empty() {
            let end = rest
                .char_indices()
                .nth(4096)
                .map_or(rest.len(), |(at, _)| at);
            let (part, remaining) = rest.split_at(end);
            if index >= sent {
                let env: TgEnvelope<TgSentMessage> = self.post_tg_api(
                    "sendMessage",
                    &serde_json::json!({"chat_id": chat_id, "text": part, "disable_web_page_preview": true}),
                ).await?;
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
                if let Some(id) = delivery {
                    self.store.mark_outbox_text_part(id, index)?;
                }
            }
            rest = remaining;
            index += 1;
        }
        Ok(last_id)
    }

    fn is_user_allowed(&self, uid: i64) -> bool {
        if self.cfg.allowed_user_ids.is_empty() {
            warn!(
                uid,
                "channels.telegram.allowed_user_ids is empty — rejecting inbound message for safety!"
            );
            return false;
        }
        self.cfg.allowed_user_ids.contains(&uid)
    }

    async fn answer_callback_query(&self, callback_id: &str, toast: &str) -> Result<()> {
        let _: TgEnvelope<serde_json::Value> = self
            .post_tg_api(
                "answerCallbackQuery",
                &serde_json::json!({
                    "callback_query_id": callback_id,
                    "text": toast,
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
        if !rec
            .user_id
            .parse()
            .is_ok_and(|uid| self.is_user_allowed(uid))
        {
            self.store
                .mark_inbound_update_status("telegram", rec.update_id, "failed")?;
            return Ok(());
        }
        if rec.kind == "callback" {
            match card_router
                .handle_callback(self, &rec.user_id, &rec.payload_text, mailbox_tx)
                .await
            {
                Ok(toast) => {
                    self.store
                        .mark_inbound_update_status("telegram", rec.update_id, "done")?;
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
            self.store
                .bind_inbound_reschedule("telegram", rec.update_id)?;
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

    fn is_enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn default_chat_id(&self) -> Option<String> {
        let cid = self.cfg.default_chat_id.trim();
        if cid.is_empty() {
            self.cfg.allowed_user_ids.first().map(|uid| uid.to_string())
        } else {
            Some(cid.to_string())
        }
    }

    async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        self.send_text_parts(chat_id, text, None).await
    }

    async fn send_outbox_text(&self, chat_id: &str, text: &str, delivery_id: &str) -> Result<()> {
        self.send_text_parts(chat_id, text, Some(delivery_id))
            .await?;
        Ok(())
    }

    async fn send_card(&self, chat_id: &str, card: &OutboundCard) -> Result<String> {
        let env: TgEnvelope<TgSentMessage> = self
            .post_tg_api(
                "sendMessage",
                &serde_json::json!({
                    "chat_id": chat_id,
                    "text": card.text,
                    "disable_web_page_preview": true,
                    "reply_markup": Self::build_reply_markup(card),
                }),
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

    async fn edit_card(&self, chat_id: &str, message_id: &str, card: &OutboundCard) -> Result<()> {
        let msg_id_num = message_id.parse::<i64>()?;
        let env: TgEnvelope<serde_json::Value> = self
            .post_tg_api(
                "editMessageText",
                &serde_json::json!({
                    "chat_id": chat_id,
                    "message_id": msg_id_num,
                    "text": card.text,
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

        // Crash recovery: clear stale in-flight claims from any previous process run, then claim & dispatch.
        self.store.reset_inbound_update_claims("telegram")?;
        let recovered = self
            .recover_pending_inbound(&mailbox_tx, &card_router)
            .await?;
        if recovered > 0 {
            info!(
                count = recovered,
                "recovered pending Telegram inbound updates from SQLite"
            );
        }

        // Periodic background inbound recovery so transient LLM/tool failures retry without restart!
        struct CancelOnDrop(CancellationToken);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let recovery_stop = shutdown.child_token();
        let _recovery_guard = CancelOnDrop(recovery_stop.clone());
        {
            let ch = Arc::clone(&self);
            let tx = mailbox_tx.clone();
            let router = Arc::clone(&card_router);
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(2));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        _ = recovery_stop.cancelled() => return,
                        _ = ch.store.inbound_advanced() => {}
                        _ = ticker.tick() => {}
                    }
                    if let Err(err) = ch.recover_pending_inbound(&tx, &router).await {
                        warn!(?err, "periodic Telegram inbound recovery failed");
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
            let poll_fut = self.post_tg_api::<Vec<TgUpdate>>("getUpdates", &poll_payload);

            let env = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                r = poll_fut => match r {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(error = %err, "Telegram getUpdates transient error; retrying in 3s");
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        continue;
                    }
                },
            };

            let Some(updates) = env.result else {
                warn!(desc = ?env.description, "Telegram getUpdates non-ok");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            };

            if updates.is_empty() {
                let _ = self
                    .recover_pending_inbound(&mailbox_tx, &card_router)
                    .await;
                continue;
            }

            // Step 1: Collect authorized updates and compute next_offset.
            let mut batch_records: Vec<InboundUpdateRecord> = Vec::new();
            let mut next_offset = offset;

            for upd in updates {
                next_offset = next_offset.max(upd.update_id + 1);
                let now = now_ms();

                if let Some(cb) = upd.callback_query {
                    if !self.is_user_allowed(cb.from.id) {
                        warn!(uid = cb.from.id, "dropped unauthorized Telegram callback");
                        continue;
                    }
                    let Some(data) = cb.data.filter(|s| !s.trim().is_empty()) else {
                        continue;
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
                    batch_records.push(InboundUpdateRecord {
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
                    });
                    continue;
                }

                if let Some(msg) = upd.message {
                    let Some(user) = msg.from else { continue };
                    if !self.is_user_allowed(user.id) {
                        debug!(
                            uid = user.id,
                            msg_id = msg.message_id,
                            "dropped unauthorized Telegram message"
                        );
                        continue;
                    }
                    let Some(text) = msg.text.map(|t| t.trim().to_string()) else {
                        continue;
                    };
                    if text.is_empty() {
                        continue;
                    }
                    batch_records.push(InboundUpdateRecord {
                        channel: "telegram".to_string(),
                        update_id: upd.update_id,
                        kind: "message".to_string(),
                        chat_id: msg.chat.id.to_string(),
                        user_id: user.id.to_string(),
                        callback_id: None,
                        payload_text: text,
                        status: "pending".to_string(),
                        created_at_ms: now,
                        updated_at_ms: now,
                    });
                }
            }

            // Step 2: Atomically persist `INSERT OR IGNORE` updates AND advance `KV_TG_OFFSET`
            // in the exact same SQLite transaction!
            self.store.stage_inbound_updates_with_offset(
                &batch_records,
                KV_TG_OFFSET,
                next_offset,
            )?;
            offset = next_offset;

            // Step 3: Claim and dispatch only unclaimed `pending` updates (`update_id ASC`),
            // preventing any re-delivered `update_id` from ever executing twice!
            self.recover_pending_inbound(&mailbox_tx, &card_router)
                .await?;
        }
    }
}
