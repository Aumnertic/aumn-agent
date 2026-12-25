use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::OmniChannelAdapter;
use super::card_feishu::FeishuCardCompiler;
use super::envelope::{DeliveryReceipt, InboundEvent, OutboundAction, OutboundTarget};
use super::error::{OmniError, OmniResult, PlatformId};
use super::feishu_auth_crypto::{FeishuRegion, FeishuTokenManager, FeishuWebhookSecurity};
use super::feishu_wire::{FeishuInboundOutcome, FeishuWireParser};
use super::slack_adapter::current_epoch_ms;
use super::thread_context::ReplyTopology;
use super::webhook_http::{RawWebhookRequest, RawWebhookResponse, WebhookEndpointHandler};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeishuAdapterConfig {
    pub app_id: String,
    pub app_secret: String,
    pub encrypt_key: Option<String>,
    pub verification_token: Option<String>,
    pub bot_open_id: Option<String>,
    pub region: FeishuRegion,
    pub api_base_url_override: Option<String>,
    pub max_signature_skew_seconds: i64,
}

impl FeishuAdapterConfig {
    pub fn new(app_id: impl Into<String>, app_secret: impl Into<String>, region: FeishuRegion) -> Self {
        Self {
            app_id: app_id.into(),
            app_secret: app_secret.into(),
            encrypt_key: None,
            verification_token: None,
            bot_open_id: None,
            region,
            api_base_url_override: None,
            max_signature_skew_seconds: 300,
        }
    }

    pub fn effective_base_url(&self) -> &str {
        self.api_base_url_override
            .as_deref()
            .unwrap_or_else(|| self.region.default_base_url())
    }
}

/// Production Feishu / Lark Bot & Interactive Card Callback adapter.
pub struct FeishuAdapter {
    cfg: FeishuAdapterConfig,
    http: Client,
    token_mgr: FeishuTokenManager,
    security: FeishuWebhookSecurity,
    parser: FeishuWireParser,
    inbound_tx: Option<mpsc::Sender<InboundEvent>>,
}

impl FeishuAdapter {
    pub fn new(
        cfg: FeishuAdapterConfig,
        inbound_tx: Option<mpsc::Sender<InboundEvent>>,
    ) -> OmniResult<Self> {
        if cfg.app_id.trim().is_empty() || cfg.app_secret.trim().is_empty() {
            return Err(OmniError::Configuration {
                platform: PlatformId::Feishu,
                reason: "app_id and app_secret must be non-empty".into(),
            });
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::Feishu,
                reason: e.to_string(),
            })?;
        let token_mgr =
            FeishuTokenManager::new(&cfg.app_id, &cfg.app_secret, cfg.effective_base_url());
        let security = FeishuWebhookSecurity::new(
            cfg.encrypt_key.clone(),
            cfg.verification_token.clone(),
            cfg.max_signature_skew_seconds,
        );
        let parser = FeishuWireParser::new(cfg.bot_open_id.clone());

        Ok(Self {
            cfg,
            http,
            token_mgr,
            security,
            parser,
            inbound_tx,
        })
    }

    pub fn token_manager(&self) -> &FeishuTokenManager {
        &self.token_mgr
    }

    pub fn security(&self) -> &FeishuWebhookSecurity {
        &self.security
    }

    fn receive_id_type(container_id: &str) -> &'static str {
        if container_id.starts_with("ou_") {
            "open_id"
        } else if container_id.starts_with("on_") {
            "union_id"
        } else {
            "chat_id"
        }
    }

    async fn send_im_message(
        &self,
        target: &OutboundTarget,
        msg_type: &str,
        content_serialized: String,
    ) -> OmniResult<DeliveryReceipt> {
        let reply_parent = target
            .thread
            .parent_message_id
            .as_deref()
            .or(target.thread.root_thread_id.as_deref())
            .filter(|s| !s.is_empty());

        let res = if let Some(parent_msg_id) = reply_parent {
            let reply_in_thread = target.thread.topology == ReplyTopology::FeishuRootParentChain;
            let path = format!("/im/v1/messages/{parent_msg_id}/reply");
            self.feishu_api_json(
                Method::POST,
                &path,
                Some(&json!({
                    "msg_type": msg_type,
                    "content": content_serialized,
                    "reply_in_thread": reply_in_thread,
                })),
            )
            .await?
        } else {
            let id_type = Self::receive_id_type(&target.container_id);
            let path = format!("/im/v1/messages?receive_id_type={id_type}");
            self.feishu_api_json(
                Method::POST,
                &path,
                Some(&json!({
                    "receive_id": target.container_id,
                    "msg_type": msg_type,
                    "content": content_serialized,
                })),
            )
            .await?
        };

        let data = res.get("data").unwrap_or(&Value::Null);
        let msg_id = data
            .get("message_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let thread_id = data
            .get("thread_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let mut receipt =
            DeliveryReceipt::single(PlatformId::Feishu, &target.container_id, msg_id, current_epoch_ms());
        receipt.thread_id = thread_id;
        Ok(receipt)
    }

    async fn feishu_api_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> OmniResult<Value> {
        // Attempt once, and automatically retry once if Feishu signals token invalidation (99991663 / 99991661).
        for attempt in 0..2 {
            let token = self
                .token_mgr
                .get_valid_token(&self.http, current_epoch_ms())
                .await?;
            let url = format!(
                "{}/{}",
                self.cfg.effective_base_url().trim_end_matches('/'),
                path.trim_start_matches('/')
            );
            let mut req = self.http.request(method.clone(), &url).bearer_auth(&token);
            if let Some(b) = body {
                req = req.json(b);
            }

            let resp = req.send().await.map_err(|e| OmniError::Transport {
                platform: PlatformId::Feishu,
                reason: e.to_string(),
            })?;
            let status = resp.status().as_u16();
            let retry_hdr = resp
                .headers()
                .get("x-ogw-ratelimit-reset")
                .or_else(|| resp.headers().get("retry-after"))
                .and_then(|v| v.to_str().ok())
                .and_then(OmniError::parse_retry_after_header);

            let text = resp.text().await.map_err(|e| OmniError::Transport {
                platform: PlatformId::Feishu,
                reason: e.to_string(),
            })?;
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(0);

            if status == 429 || code == 99991400 {
                return Err(OmniError::RateLimited {
                    platform: PlatformId::Feishu,
                    route: path.to_string(),
                    retry_after_ms: retry_hdr.unwrap_or(1_200),
                    global: false,
                });
            }

            if matches!(code, 99991663 | 99991661 | 99991664) {
                self.token_mgr.invalidate().await;
                if attempt == 0 {
                    continue;
                }
                return Err(OmniError::AuthFailure {
                    platform: PlatformId::Feishu,
                    reason: format!("Feishu tenant_access_token rejected (code={code})"),
                    token_expired: true,
                });
            }

            if !(200..=299).contains(&status) || code != 0 {
                return Err(OmniError::UpstreamApi {
                    platform: PlatformId::Feishu,
                    endpoint: path.to_string(),
                    status,
                    error_code: (code != 0).then(|| code.to_string()),
                    body_excerpt: OmniError::sanitize_body_excerpt(&text, 240),
                });
            }
            return Ok(parsed);
        }

        Err(OmniError::AuthFailure {
            platform: PlatformId::Feishu,
            reason: "exhausted Feishu token refresh retry".into(),
            token_expired: true,
        })
    }
}

#[async_trait]
impl OmniChannelAdapter for FeishuAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::Feishu
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        match action {
            OutboundAction::SendText { target, text, .. } => {
                let content_str = serde_json::to_string(&json!({ "text": text }))?;
                self.send_im_message(&target, "text", content_str).await
            }
            OutboundAction::EditText { edit_target, text, .. } => {
                // Feishu IM v1 PATCH supports updating Interactive Cards in-place; wrap updated text
                // as a minimal Schema 2.0 Markdown card so streaming edits work seamlessly.
                let card_str = serde_json::to_string(&json!({
                    "schema": "2.0",
                    "body": { "elements": [{ "tag": "markdown", "content": text }] }
                }))?;
                let path = format!("/im/v1/messages/{}", edit_target.message_id);
                self.feishu_api_json(
                    Method::PATCH,
                    &path,
                    Some(&json!({ "content": card_str })),
                )
                .await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Feishu,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendCard { target, card } => {
                let compiled = FeishuCardCompiler::compile(&card)?;
                let content_str = serde_json::to_string(&compiled.card_json)?;
                self.send_im_message(&target, "interactive", content_str).await
            }
            OutboundAction::UpdateCard { edit_target, card } => {
                let compiled = FeishuCardCompiler::compile(&card)?;
                let content_str = serde_json::to_string(&compiled.card_json)?;
                let path = format!("/im/v1/messages/{}", edit_target.message_id);
                self.feishu_api_json(
                    Method::PATCH,
                    &path,
                    Some(&json!({ "content": content_str })),
                )
                .await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Feishu,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendAttachment { target, attachment } => {
                let link_text = match (&attachment.caption, &attachment.external_url) {
                    (Some(cap), Some(url)) => format!("{cap}\n{url}"),
                    (None, Some(url)) => format!("📎 {}: {url}", attachment.filename),
                    _ => format!("📎 {}", attachment.filename),
                };
                let content_str = serde_json::to_string(&json!({ "text": link_text }))?;
                self.send_im_message(&target, "text", content_str).await
            }
            OutboundAction::DeleteMessage { edit_target } => {
                let path = format!("/im/v1/messages/{}", edit_target.message_id);
                self.feishu_api_json(Method::DELETE, &path, None).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Feishu,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::AddReaction { edit_target, emoji } => {
                let path = format!("/im/v1/messages/{}/reactions", edit_target.message_id);
                self.feishu_api_json(
                    Method::POST,
                    &path,
                    Some(&json!({ "reaction_type": { "emoji_type": emoji } })),
                )
                .await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Feishu,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendTypingIndicator { target } => {
                Ok(DeliveryReceipt::single(PlatformId::Feishu, target.container_id, None, current_epoch_ms()))
            }
            OutboundAction::AcknowledgeCallback { target, ack } => {
                if let Some(card) = ack.replacement_card {
                    let compiled = FeishuCardCompiler::compile(&card)?;
                    let content_str = serde_json::to_string(&compiled.card_json)?;
                    return self.send_im_message(&target, "interactive", content_str).await;
                }
                Ok(DeliveryReceipt::single(PlatformId::Feishu, target.container_id, None, current_epoch_ms()))
            }
        }
    }

    async fn health_check(&self) -> OmniResult<()> {
        let _ = self
            .token_mgr
            .get_valid_token(&self.http, current_epoch_ms())
            .await?;
        Ok(())
    }
}

#[async_trait]
impl WebhookEndpointHandler for FeishuAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::Feishu
    }

    async fn handle_request(&self, req: RawWebhookRequest, now_ms: i64) -> RawWebhookResponse {
        let Ok(parsed) = serde_json::from_slice::<Value>(&req.body) else {
            return RawWebhookResponse::json(400, &json!({ "code": 400, "msg": "invalid_json" }));
        };

        if let Err(err) = self.security.verify_webhook(&req, &parsed, now_ms) {
            return RawWebhookResponse::json(401, &json!({ "code": 401, "msg": err.to_string() }));
        }

        let raw_event_id = parsed
            .get("header")
            .and_then(|h| h.get("event_id"))
            .or_else(|| parsed.get("uuid"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !self.security.check_and_record_event_id(raw_event_id, now_ms) {
            return RawWebhookResponse::json(200, &json!({ "code": 0, "msg": "duplicate_ignored" }));
        }

        match self.parser.parse_payload(&parsed, now_ms) {
            Ok(FeishuInboundOutcome::UrlVerification { challenge }) => {
                RawWebhookResponse::json(200, &json!({ "challenge": challenge }))
            }
            Ok(FeishuInboundOutcome::DuplicateOrIgnored { .. }) => {
                RawWebhookResponse::json(200, &json!({ "code": 0 }))
            }
            Ok(FeishuInboundOutcome::Event { event, sync_response_json }) => {
                if let Some(tx) = &self.inbound_tx {
                    let _ = tx.try_send(*event);
                }
                RawWebhookResponse::json(200, &sync_response_json.unwrap_or_else(|| json!({ "code": 0 })))
            }
            Err(err) => RawWebhookResponse::json(400, &json!({ "code": 400, "msg": err.to_string() })),
        }
    }
}
