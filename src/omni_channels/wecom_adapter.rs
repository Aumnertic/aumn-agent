use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use super::OmniChannelAdapter;
use super::card_ast::{ButtonStyle, CardNode, CardWidget, UniversalCard};
use super::card_plaintext::{NumericActionBinding, PlainTextCardCompiler};
use super::chunker::MarkdownChunker;
use super::envelope::{DeliveryReceipt, InboundEvent, InboundPayload, OutboundAction, OutboundTarget};
use super::error::{OmniError, OmniResult, PlatformId};
use super::slack_adapter::current_epoch_ms;
use super::webhook_http::{
    RawWebhookRequest, RawWebhookResponse, WebhookEndpointHandler, percent_encode_component,
};
use super::wecom_xml_crypto::{WeComCallbackVerifier, WeComWireParser, parse_wecom_xml};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeComAdapterConfig {
    pub corp_id: String,
    pub corp_secret: String,
    pub agent_id: i64,
    pub callback_token: String,
    /// Optional WeCom Group Robot webhook key (`https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=...`).
    pub group_webhook_key: Option<String>,
    pub api_base_url: String,
    pub max_signature_skew_seconds: i64,
}

impl WeComAdapterConfig {
    pub fn new(
        corp_id: impl Into<String>,
        corp_secret: impl Into<String>,
        agent_id: i64,
        callback_token: impl Into<String>,
    ) -> Self {
        Self {
            corp_id: corp_id.into(),
            corp_secret: corp_secret.into(),
            agent_id,
            callback_token: callback_token.into(),
            group_webhook_key: None,
            api_base_url: "https://qyapi.weixin.qq.com/cgi-bin".into(),
            max_signature_skew_seconds: 600,
        }
    }
}

#[derive(Debug, Clone)]
struct WeComAccessToken {
    token: String,
    expires_at_ms: i64,
}

/// Production WeCom (Enterprise WeChat) Application & Group Webhook Robot Adapter.
pub struct WeComAdapter {
    cfg: WeComAdapterConfig,
    http: Client,
    verifier: WeComCallbackVerifier,
    token_cache: AsyncMutex<Option<WeComAccessToken>>,
    numeric_bindings: Mutex<HashMap<String, Vec<NumericActionBinding>>>,
    inbound_tx: Option<mpsc::Sender<InboundEvent>>,
}

impl WeComAdapter {
    pub fn new(
        cfg: WeComAdapterConfig,
        inbound_tx: Option<mpsc::Sender<InboundEvent>>,
    ) -> OmniResult<Self> {
        if cfg.callback_token.trim().is_empty()
            && cfg.corp_secret.trim().is_empty()
            && cfg.group_webhook_key.is_none()
        {
            return Err(OmniError::Configuration {
                platform: PlatformId::WeCom,
                reason: "WeCom requires corp_secret/callback_token or group_webhook_key".into(),
            });
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::WeCom,
                reason: e.to_string(),
            })?;
        let verifier = WeComCallbackVerifier::new(&cfg.callback_token, cfg.max_signature_skew_seconds);
        Ok(Self {
            cfg,
            http,
            verifier,
            token_cache: AsyncMutex::new(None),
            numeric_bindings: Mutex::new(HashMap::new()),
            inbound_tx,
        })
    }

    pub fn verifier(&self) -> &WeComCallbackVerifier {
        &self.verifier
    }

    /// Compile a `UniversalCard` into a WeCom `template_card` (`button_interaction`) JSON object
    /// when callback buttons are present (up to 6 buttons per WeCom spec), or `markdown` fallback.
    pub fn compile_wecom_template_card(card: &UniversalCard) -> Option<Value> {
        let mut button_list = Vec::new();
        for node in &card.nodes {
            if let CardNode::ActionGroup { widgets, .. } = node {
                for widget in widgets {
                    if let CardWidget::Button(btn) = widget
                        && !btn.disabled
                        && !matches!(btn.style, ButtonStyle::Link { .. })
                    {
                        let style_num = match btn.style {
                            ButtonStyle::Primary | ButtonStyle::Success => 1,
                            ButtonStyle::Danger => 3,
                            _ => 2,
                        };
                        button_list.push(json!({
                            "text": btn.label.chars().take(16).collect::<String>(),
                            "style": style_num,
                            "key": btn.action_id,
                        }));
                    }
                }
            }
        }
        if button_list.is_empty() {
            return None;
        }
        button_list.truncate(6);

        let main_title = card
            .header
            .as_ref()
            .map(|h| h.title.clone())
            .unwrap_or_else(|| "Action Required".into());
        let sub_title = card
            .header
            .as_ref()
            .and_then(|h| h.subtitle.clone())
            .unwrap_or_else(|| card.notification_summary());

        let mut horizontal_list = Vec::new();
        for node in &card.nodes {
            if let CardNode::KeyValueList { items, .. } = node {
                for kv in items.iter().take(6) {
                    horizontal_list.push(json!({
                        "keyname": kv.key.chars().take(12).collect::<String>(),
                        "value": kv.value.chars().take(30).collect::<String>(),
                    }));
                }
            }
        }

        Some(json!({
            "card_type": "button_interaction",
            "main_title": {
                "title": main_title.chars().take(36).collect::<String>(),
                "desc": sub_title.chars().take(44).collect::<String>(),
            },
            "horizontal_content_list": horizontal_list,
            "task_id": card.card_id,
            "button_list": button_list,
        }))
    }

    async fn get_access_token(&self, now_ms: i64) -> OmniResult<String> {
        let mut guard = self.token_cache.lock().await;
        if let Some(tok) = guard.as_ref()
            && now_ms + 300_000 < tok.expires_at_ms
        {
            return Ok(tok.token.clone());
        }
        let url = format!(
            "{}/gettoken?corpid={}&corpsecret={}",
            self.cfg.api_base_url.trim_end_matches('/'),
            percent_encode_component(&self.cfg.corp_id),
            percent_encode_component(&self.cfg.corp_secret),
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::WeCom,
                reason: e.to_string(),
            })?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| OmniError::Transport { platform: PlatformId::WeCom, reason: e.to_string() })?;
        let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(-1);
        if errcode != 0 {
            return Err(OmniError::AuthFailure {
                platform: PlatformId::WeCom,
                reason: format!("WeCom gettoken errcode={errcode}: {val}"),
                token_expired: false,
            });
        }
        let token = val
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| OmniError::AuthFailure {
                platform: PlatformId::WeCom,
                reason: "WeCom gettoken missing access_token".into(),
                token_expired: false,
            })?
            .to_string();
        let expires_in = val.get("expires_in").and_then(Value::as_i64).unwrap_or(7_200);
        *guard = Some(WeComAccessToken {
            token: token.clone(),
            expires_at_ms: now_ms + expires_in.max(60) * 1_000,
        });
        Ok(token)
    }

    async fn invalidate_token(&self) {
        let mut guard = self.token_cache.lock().await;
        *guard = None;
    }

    async fn call_app_api(&self, endpoint: &str, payload: &Value) -> OmniResult<Value> {
        for attempt in 0..2 {
            let token = self.get_access_token(current_epoch_ms()).await?;
            let url = format!(
                "{}/{endpoint}?access_token={}",
                self.cfg.api_base_url.trim_end_matches('/'),
                percent_encode_component(&token)
            );
            let resp = self
                .http
                .post(&url)
                .json(payload)
                .send()
                .await
                .map_err(|e| OmniError::Transport {
                    platform: PlatformId::WeCom,
                    reason: e.to_string(),
                })?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);

            if matches!(errcode, 40014 | 42001) {
                self.invalidate_token().await;
                if attempt == 0 {
                    continue;
                }
                return Err(OmniError::AuthFailure {
                    platform: PlatformId::WeCom,
                    reason: format!("WeCom access_token expired (errcode={errcode})"),
                    token_expired: true,
                });
            }
            if errcode == 45009 {
                return Err(OmniError::RateLimited {
                    platform: PlatformId::WeCom,
                    route: endpoint.to_string(),
                    retry_after_ms: 5_000,
                    global: false,
                });
            }
            if !(200..=299).contains(&status) || errcode != 0 {
                return Err(OmniError::UpstreamApi {
                    platform: PlatformId::WeCom,
                    endpoint: endpoint.to_string(),
                    status,
                    error_code: Some(errcode.to_string()),
                    body_excerpt: OmniError::sanitize_body_excerpt(&text, 240),
                });
            }
            return Ok(val);
        }
        Err(OmniError::AuthFailure {
            platform: PlatformId::WeCom,
            reason: "WeCom token refresh retries exhausted".into(),
            token_expired: true,
        })
    }

    async fn send_group_webhook(&self, key: &str, body: &Value) -> OmniResult<DeliveryReceipt> {
        let url = format!(
            "{}/webhook/send?key={}",
            self.cfg.api_base_url.trim_end_matches('/'),
            percent_encode_component(key)
        );
        let resp = self
            .http
            .post(&url)
            .json(body)
            .send()
            .await
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::WeCom,
                reason: e.to_string(),
            })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);
        if !(200..=299).contains(&status) || errcode != 0 {
            return Err(OmniError::UpstreamApi {
                platform: PlatformId::WeCom,
                endpoint: "webhook/send".into(),
                status,
                error_code: Some(errcode.to_string()),
                body_excerpt: OmniError::sanitize_body_excerpt(&text, 240),
            });
        }
        Ok(DeliveryReceipt::single(PlatformId::WeCom, "webhook_group", None, current_epoch_ms()))
    }

    async fn send_segmented_markdown(&self, target: &OutboundTarget, text: &str) -> OmniResult<DeliveryReceipt> {
        let chunks = MarkdownChunker::for_platform(PlatformId::WeCom).chunk(text);
        let total = chunks.len().max(1);
        let mut last_msg_id = None;

        for chunk in chunks {
            if let Some(wh_key) = &self.cfg.group_webhook_key
                && target.container_id == "webhook_group"
            {
                self.send_group_webhook(
                    wh_key,
                    &json!({ "msgtype": "markdown", "markdown": { "content": chunk.content } }),
                )
                .await?;
            } else {
                let res = self
                    .call_app_api(
                        "message/send",
                        &json!({
                            "touser": target.container_id,
                            "msgtype": "markdown",
                            "agentid": self.cfg.agent_id,
                            "markdown": { "content": chunk.content },
                        }),
                    )
                    .await?;
                last_msg_id = res.get("msgid").and_then(Value::as_str).map(ToOwned::to_owned);
            }
        }
        let mut receipt =
            DeliveryReceipt::single(PlatformId::WeCom, &target.container_id, last_msg_id, current_epoch_ms());
        receipt.chunk_count = total;
        Ok(receipt)
    }

    fn upgrade_numeric_reply(&self, mut ev: InboundEvent) -> InboundEvent {
        if let Some(text) = ev.plain_text().map(ToOwned::to_owned) {
            let guard = self.numeric_bindings.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(bindings) = guard.get(&ev.scope.container_id)
                && let Some(cb) = PlainTextCardCompiler::resolve_text_reply(
                    &text,
                    bindings,
                    ev.platform_message_id.clone(),
                )
            {
                ev.payload = InboundPayload::CardAction(cb);
            }
        }
        ev
    }
}

#[async_trait]
impl OmniChannelAdapter for WeComAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::WeCom
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        match action {
            OutboundAction::SendText { target, text, .. } => {
                self.send_segmented_markdown(&target, &text).await
            }
            OutboundAction::SendCard { target, card } => {
                card.validate()?;
                let plain = PlainTextCardCompiler::new(false).compile(&card)?;
                if !plain.numeric_bindings.is_empty() {
                    self.numeric_bindings
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(target.container_id.clone(), plain.numeric_bindings);
                }

                if target.container_id != "webhook_group"
                    && !self.cfg.corp_secret.is_empty()
                    && let Some(tpl) = Self::compile_wecom_template_card(&card)
                {
                    let res = self
                        .call_app_api(
                            "message/send",
                            &json!({
                                "touser": target.container_id,
                                "msgtype": "template_card",
                                "agentid": self.cfg.agent_id,
                                "template_card": tpl,
                            }),
                        )
                        .await?;
                    let mid = res.get("msgid").and_then(Value::as_str).map(ToOwned::to_owned);
                    return Ok(DeliveryReceipt::single(
                        PlatformId::WeCom,
                        target.container_id,
                        mid,
                        current_epoch_ms(),
                    ));
                }
                self.send_segmented_markdown(&target, &plain.rendered_text).await
            }
            OutboundAction::UpdateCard { edit_target, card } => {
                if let Some(resp_code) = edit_target.interaction_token.as_deref()
                    && let Some(tpl) = Self::compile_wecom_template_card(&card)
                {
                    self.call_app_api(
                        "message/update_template_card",
                        &json!({
                            "agentid": self.cfg.agent_id,
                            "response_code": resp_code,
                            "template_card": tpl,
                        }),
                    )
                    .await?;
                    return Ok(DeliveryReceipt::single(
                        PlatformId::WeCom,
                        edit_target.container_id,
                        Some(edit_target.message_id),
                        current_epoch_ms(),
                    ));
                }
                let plain = PlainTextCardCompiler::new(false).compile(&card)?;
                self.send_segmented_markdown(
                    &OutboundTarget::direct_channel(PlatformId::WeCom, edit_target.container_id),
                    &plain.rendered_text,
                )
                .await
            }
            OutboundAction::DeleteMessage { edit_target } => {
                self.call_app_api("message/recall", &json!({ "msgid": edit_target.message_id }))
                    .await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::WeCom,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendAttachment { target, attachment } => {
                let text = format!(
                    "📎 **{}** {}",
                    attachment.filename,
                    attachment.external_url.as_deref().unwrap_or("")
                );
                self.send_segmented_markdown(&target, &text).await
            }
            OutboundAction::EditText { edit_target, text, .. } => {
                self.send_segmented_markdown(
                    &OutboundTarget::direct_channel(PlatformId::WeCom, edit_target.container_id),
                    &text,
                )
                .await
            }
            OutboundAction::AddReaction { edit_target, .. } => Ok(DeliveryReceipt::single(
                PlatformId::WeCom,
                edit_target.container_id,
                Some(edit_target.message_id),
                current_epoch_ms(),
            )),
            OutboundAction::SendTypingIndicator { target } => {
                Ok(DeliveryReceipt::single(PlatformId::WeCom, target.container_id, None, current_epoch_ms()))
            }
            OutboundAction::AcknowledgeCallback { target, ack } => {
                if let Some(code) = target.interaction_token.as_deref() {
                    let _ = self
                        .call_app_api(
                            "message/update_template_card",
                            &json!({
                                "agentid": self.cfg.agent_id,
                                "response_code": code,
                                "button": { "replace_name": ack.toast_notice.as_deref().unwrap_or("Processed") }
                            }),
                        )
                        .await;
                }
                Ok(DeliveryReceipt::single(PlatformId::WeCom, target.container_id, None, current_epoch_ms()))
            }
        }
    }
}

#[async_trait]
impl WebhookEndpointHandler for WeComAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::WeCom
    }

    async fn handle_request(&self, req: RawWebhookRequest, now_ms: i64) -> RawWebhookResponse {
        let sig = req
            .query_params
            .get("msg_signature")
            .or_else(|| req.query_params.get("signature"))
            .map(String::as_str)
            .unwrap_or("");
        let ts = req.query_params.get("timestamp").map(String::as_str).unwrap_or("");
        let nonce = req.query_params.get("nonce").map(String::as_str).unwrap_or("");

        // WeCom GET callback URL verification (`?msg_signature=...&timestamp=...&nonce=...&echostr=...`).
        if req.method == "GET" {
            let echostr = req.query_params.get("echostr").map(String::as_str).unwrap_or("");
            if let Err(err) = self.verifier.verify_signature(sig, ts, nonce, echostr, now_ms) {
                return RawWebhookResponse::text(401, err.to_string());
            }
            return RawWebhookResponse::text(200, echostr.to_string());
        }

        let Ok(body_str) = req.body_utf8(PlatformId::WeCom) else {
            return RawWebhookResponse::text(400, "invalid utf8");
        };

        let trimmed = body_str.trim();
        if trimmed.starts_with('<') {
            let fields = match parse_wecom_xml(trimmed) {
                Ok(f) => f,
                Err(e) => return RawWebhookResponse::text(400, e.to_string()),
            };
            let signed_piece = fields.get("Encrypt").map(String::as_str).unwrap_or("");
            if !sig.is_empty()
                && let Err(err) = self.verifier.verify_signature(sig, ts, nonce, signed_piece, now_ms)
            {
                return RawWebhookResponse::text(401, err.to_string());
            }
            match WeComWireParser::parse_xml_fields(&fields, now_ms) {
                Ok(Some(ev)) => {
                    let upgraded = self.upgrade_numeric_reply(ev);
                    if let Some(tx) = &self.inbound_tx {
                        let _ = tx.try_send(upgraded);
                    }
                    RawWebhookResponse::text(200, "success")
                }
                Ok(None) => RawWebhookResponse::text(200, "success"),
                Err(e) => RawWebhookResponse::text(400, e.to_string()),
            }
        } else {
            if !sig.is_empty()
                && let Err(err) = self.verifier.verify_signature(sig, ts, nonce, trimmed, now_ms)
            {
                return RawWebhookResponse::json(401, &json!({ "errcode": 401, "errmsg": err.to_string() }));
            }
            let Ok(root) = serde_json::from_str::<Value>(trimmed) else {
                return RawWebhookResponse::json(400, &json!({ "errcode": 400, "errmsg": "invalid_json" }));
            };
            match WeComWireParser::parse_json_payload(&root, now_ms) {
                Ok(Some(ev)) => {
                    let upgraded = self.upgrade_numeric_reply(ev);
                    if let Some(tx) = &self.inbound_tx {
                        let _ = tx.try_send(upgraded);
                    }
                    RawWebhookResponse::json(200, &json!({ "errcode": 0, "errmsg": "ok" }))
                }
                Ok(None) => RawWebhookResponse::json(200, &json!({ "errcode": 0, "errmsg": "ignored" })),
                Err(e) => RawWebhookResponse::json(400, &json!({ "errcode": 400, "errmsg": e.to_string() })),
            }
        }
    }
}
