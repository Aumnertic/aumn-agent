use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use super::OmniChannelAdapter;
use super::card_plaintext::{CompiledPlatformCard, NumericActionBinding, PlainTextCardCompiler, UniversalCardCompiler};
use super::dingtalk_wire::{
    DingTalkInboundOutcome, DingTalkSignatureCodec, DingTalkStreamFrame, DingTalkWireParser,
};
use super::envelope::{DeliveryReceipt, InboundEvent, InboundPayload, OutboundAction, OutboundTarget};
use super::error::{OmniError, OmniResult, PlatformId};
use super::slack_adapter::current_epoch_ms;
use super::webhook_http::{RawWebhookRequest, RawWebhookResponse, WebhookEndpointHandler};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DingTalkAdapterConfig {
    pub client_id: String,
    pub client_secret: String,
    pub robot_code: String,
    /// Optional Custom Group Robot base webhook URL (`https://oapi.dingtalk.com/robot/send?access_token=...`).
    pub custom_webhook_url: Option<String>,
    pub openapi_base_url: String,
    pub max_signature_skew_seconds: i64,
}

impl DingTalkAdapterConfig {
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        robot_code: impl Into<String>,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            robot_code: robot_code.into(),
            custom_webhook_url: None,
            openapi_base_url: "https://api.dingtalk.com".into(),
            max_signature_skew_seconds: 3_600,
        }
    }
}

#[derive(Debug, Clone)]
struct DingTalkToken {
    access_token: String,
    expires_at_ms: i64,
}

#[derive(Default)]
struct DingTalkSessionMemory {
    /// Cached temporary `sessionWebhook` URLs captured from inbound DingTalk conversations.
    session_webhooks: HashMap<String, String>,
    /// Active numeric bindings per conversation for interactive ActionCard replies.
    numeric_bindings: HashMap<String, Vec<NumericActionBinding>>,
}

/// Production DingTalk Stream/Webhook Signed Enterprise Robot Adapter.
pub struct DingTalkAdapter {
    cfg: DingTalkAdapterConfig,
    http: Client,
    signer: DingTalkSignatureCodec,
    parser: DingTalkWireParser,
    token_cache: AsyncMutex<Option<DingTalkToken>>,
    memory: Mutex<DingTalkSessionMemory>,
    inbound_tx: Option<mpsc::Sender<InboundEvent>>,
}

impl DingTalkAdapter {
    pub fn new(
        cfg: DingTalkAdapterConfig,
        inbound_tx: Option<mpsc::Sender<InboundEvent>>,
    ) -> OmniResult<Self> {
        if cfg.client_secret.trim().is_empty() {
            return Err(OmniError::Configuration {
                platform: PlatformId::DingTalk,
                reason: "client_secret must be non-empty".into(),
            });
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::DingTalk,
                reason: e.to_string(),
            })?;
        let signer = DingTalkSignatureCodec::new(&cfg.client_secret, cfg.max_signature_skew_seconds);
        let parser = DingTalkWireParser::new(Some(cfg.robot_code.clone()));

        Ok(Self {
            cfg,
            http,
            signer,
            parser,
            token_cache: AsyncMutex::new(None),
            memory: Mutex::new(DingTalkSessionMemory::default()),
            inbound_tx,
        })
    }

    pub fn signer(&self) -> &DingTalkSignatureCodec {
        &self.signer
    }

    /// Negotiate a DingTalk Stream Mode WebSocket endpoint ticket (`/v1.0/gateway/connections/open`).
    pub async fn open_stream_ticket(&self) -> OmniResult<(String, String)> {
        let url = format!(
            "{}/v1.0/gateway/connections/open",
            self.cfg.openapi_base_url.trim_end_matches('/')
        );
        let resp = self
            .http
            .post(&url)
            .json(&json!({
                "clientId": self.cfg.client_id,
                "clientSecret": self.cfg.client_secret,
                "subscriptions": [
                    { "type": "CALLBACK", "topic": "/v1.0/im/bot/messages/get" },
                    { "type": "CALLBACK", "topic": "/v1.0/card/instances/callback" }
                ],
                "ua": "aumn-agent-omni/0.4.1"
            }))
            .send()
            .await
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::DingTalk,
                reason: e.to_string(),
            })?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| OmniError::Transport { platform: PlatformId::DingTalk, reason: e.to_string() })?;
        let endpoint = val
            .get("endpoint")
            .and_then(Value::as_str)
            .ok_or_else(|| OmniError::AuthFailure {
                platform: PlatformId::DingTalk,
                reason: format!("DingTalk stream open missing endpoint: {val}"),
                token_expired: false,
            })?
            .to_string();
        let ticket = val
            .get("ticket")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok((endpoint, ticket))
    }

    /// Handle an incoming Stream Mode frame and return the optional ACK frame to write back.
    pub fn handle_stream_frame(
        &self,
        frame: &DingTalkStreamFrame,
        now_ms: i64,
    ) -> OmniResult<Option<DingTalkStreamFrame>> {
        match self.parser.parse_stream_frame(frame, now_ms)? {
            DingTalkInboundOutcome::SystemPing { pong_data } => {
                Ok(Some(frame.build_ack_frame(&pong_data)))
            }
            DingTalkInboundOutcome::Ignored { .. } => Ok(Some(frame.build_ack_frame(&json!({})))),
            DingTalkInboundOutcome::Event(ev) => {
                let upgraded = self.record_session_and_upgrade(*ev);
                if let Some(tx) = &self.inbound_tx {
                    let _ = tx.try_send(upgraded);
                }
                Ok(Some(frame.build_ack_frame(&json!({ "status": "SUCCESS" }))))
            }
        }
    }

    fn record_session_and_upgrade(&self, mut ev: InboundEvent) -> InboundEvent {
        let mut guard = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(wh) = ev.raw_attributes.get("session_webhook").and_then(Value::as_str) {
            guard
                .session_webhooks
                .insert(ev.scope.container_id.clone(), wh.to_string());
        }
        if let Some(text) = ev.plain_text().map(ToOwned::to_owned)
            && let Some(bindings) = guard.numeric_bindings.get(&ev.scope.container_id)
            && let Some(cb) = PlainTextCardCompiler::resolve_text_reply(
                &text,
                bindings,
                ev.platform_message_id.clone(),
            )
        {
            ev.payload = InboundPayload::CardAction(cb);
        }
        ev
    }

    async fn get_openapi_token(&self, now_ms: i64) -> OmniResult<String> {
        let mut guard = self.token_cache.lock().await;
        if let Some(tok) = guard.as_ref()
            && now_ms + 300_000 < tok.expires_at_ms
        {
            return Ok(tok.access_token.clone());
        }
        let url = format!(
            "{}/v1.0/oauth2/accessToken",
            self.cfg.openapi_base_url.trim_end_matches('/')
        );
        let resp = self
            .http
            .post(&url)
            .json(&json!({
                "appKey": self.cfg.client_id,
                "appSecret": self.cfg.client_secret,
            }))
            .send()
            .await
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::DingTalk,
                reason: e.to_string(),
            })?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| OmniError::Transport { platform: PlatformId::DingTalk, reason: e.to_string() })?;
        let access_token = val
            .get("accessToken")
            .and_then(Value::as_str)
            .ok_or_else(|| OmniError::AuthFailure {
                platform: PlatformId::DingTalk,
                reason: format!("DingTalk oauth2/accessToken failed: {val}"),
                token_expired: false,
            })?
            .to_string();
        let expire_in = val.get("expireIn").and_then(Value::as_i64).unwrap_or(7_200);
        *guard = Some(DingTalkToken {
            access_token: access_token.clone(),
            expires_at_ms: now_ms + expire_in.max(60) * 1_000,
        });
        Ok(access_token)
    }

    async fn post_webhook_payload(
        &self,
        target: &OutboundTarget,
        webhook_body: &Value,
    ) -> OmniResult<Option<DeliveryReceipt>> {
        let session_wh = target.response_url.clone().or_else(|| {
            self.memory
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .session_webhooks
                .get(&target.container_id)
                .cloned()
        });

        let resolved_url = if let Some(swh) = session_wh {
            swh
        } else if let Some(custom_wh) = &self.cfg.custom_webhook_url {
            self.signer.sign_custom_webhook_url(custom_wh, current_epoch_ms())
        } else {
            return Ok(None);
        };

        let resp = self
            .http
            .post(&resolved_url)
            .json(webhook_body)
            .send()
            .await
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::DingTalk,
                reason: e.to_string(),
            })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let errcode = parsed.get("errcode").and_then(Value::as_i64).unwrap_or(0);
        if !(200..=299).contains(&status) || errcode != 0 {
            if errcode == 130101 {
                return Err(OmniError::RateLimited {
                    platform: PlatformId::DingTalk,
                    route: "robot/send".into(),
                    retry_after_ms: 3_000,
                    global: false,
                });
            }
            return Err(OmniError::UpstreamApi {
                platform: PlatformId::DingTalk,
                endpoint: "robot_webhook".into(),
                status,
                error_code: Some(errcode.to_string()),
                body_excerpt: OmniError::sanitize_body_excerpt(&text, 240),
            });
        }
        Ok(Some(DeliveryReceipt::single(
            PlatformId::DingTalk,
            &target.container_id,
            None,
            current_epoch_ms(),
        )))
    }

    async fn send_proactive_openapi(
        &self,
        target: &OutboundTarget,
        msg_key: &str,
        msg_param: &Value,
    ) -> OmniResult<DeliveryReceipt> {
        let now = current_epoch_ms();
        let token = self.get_openapi_token(now).await?;
        let is_group = target.container_id.starts_with("cid");
        let (path, payload) = if is_group {
            (
                "/v1.0/robot/groupMessages/send",
                json!({
                    "robotCode": self.cfg.robot_code,
                    "openConversationId": target.container_id,
                    "msgKey": msg_key,
                    "msgParam": msg_param.to_string(),
                }),
            )
        } else {
            (
                "/v1.0/robot/oToMessages/batchSend",
                json!({
                    "robotCode": self.cfg.robot_code,
                    "userIds": [target.container_id],
                    "msgKey": msg_key,
                    "msgParam": msg_param.to_string(),
                }),
            )
        };
        let url = format!("{}{path}", self.cfg.openapi_base_url.trim_end_matches('/'));
        let resp = self
            .http
            .post(&url)
            .header("x-acs-dingtalk-access-token", token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::DingTalk,
                reason: e.to_string(),
            })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..=299).contains(&status) {
            return Err(OmniError::UpstreamApi {
                platform: PlatformId::DingTalk,
                endpoint: path.into(),
                status,
                error_code: None,
                body_excerpt: OmniError::sanitize_body_excerpt(&text, 240),
            });
        }
        let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let qkey = val
            .get("processQueryKey")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        Ok(DeliveryReceipt::single(PlatformId::DingTalk, &target.container_id, qkey, now))
    }
}

#[async_trait]
impl OmniChannelAdapter for DingTalkAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::DingTalk
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        match action {
            OutboundAction::SendText { target, text, .. } => {
                let title = text.lines().next().unwrap_or("Message").chars().take(40).collect::<String>();
                let wh_body = json!({
                    "msgtype": "markdown",
                    "markdown": { "title": title, "text": text }
                });
                if let Some(receipt) = self.post_webhook_payload(&target, &wh_body).await? {
                    return Ok(receipt);
                }
                self.send_proactive_openapi(
                    &target,
                    "sampleMarkdown",
                    &json!({ "title": title, "text": text }),
                )
                .await
            }
            OutboundAction::SendCard { target, card } => {
                let compiled =
                    UniversalCardCompiler::new().compile_for_platform(&card, PlatformId::DingTalk)?;
                if !compiled.numeric_bindings().is_empty() {
                    let mut guard = self.memory.lock().unwrap_or_else(|e| e.into_inner());
                    guard.numeric_bindings.insert(
                        target.container_id.clone(),
                        compiled.numeric_bindings().to_vec(),
                    );
                }
                let wire_json = compiled.to_wire_json();
                if let Some(receipt) = self.post_webhook_payload(&target, &wire_json).await? {
                    return Ok(receipt);
                }
                if let CompiledPlatformCard::DingTalkActionCard { title, markdown_body, .. } = compiled {
                    return self
                        .send_proactive_openapi(
                            &target,
                            "sampleMarkdown",
                            &json!({ "title": title, "text": markdown_body }),
                        )
                        .await;
                }
                Ok(DeliveryReceipt::single(PlatformId::DingTalk, target.container_id, None, current_epoch_ms()))
            }
            OutboundAction::SendAttachment { target, attachment } => {
                let text = format!(
                    "📎 **{}** {}",
                    attachment.filename,
                    attachment.external_url.as_deref().unwrap_or("")
                );
                self.dispatch(OutboundAction::SendText {
                    target,
                    text,
                    disable_link_preview: false,
                    silent_notification: false,
                })
                .await
            }
            OutboundAction::EditText { edit_target, text, .. } => {
                // DingTalk robots append a follow-up update when editing is requested on webhook channels.
                self.dispatch(OutboundAction::SendText {
                    target: OutboundTarget::direct_channel(PlatformId::DingTalk, edit_target.container_id),
                    text,
                    disable_link_preview: false,
                    silent_notification: true,
                })
                .await
            }
            OutboundAction::UpdateCard { edit_target, card } => {
                self.dispatch(OutboundAction::SendCard {
                    target: OutboundTarget::direct_channel(PlatformId::DingTalk, edit_target.container_id),
                    card,
                })
                .await
            }
            OutboundAction::DeleteMessage { edit_target }
            | OutboundAction::AddReaction { edit_target, .. } => Ok(DeliveryReceipt::single(
                PlatformId::DingTalk,
                edit_target.container_id,
                Some(edit_target.message_id),
                current_epoch_ms(),
            )),
            OutboundAction::SendTypingIndicator { target }
            | OutboundAction::AcknowledgeCallback { target, .. } => Ok(DeliveryReceipt::single(
                PlatformId::DingTalk,
                target.container_id,
                None,
                current_epoch_ms(),
            )),
        }
    }
}

#[async_trait]
impl WebhookEndpointHandler for DingTalkAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::DingTalk
    }

    async fn handle_request(&self, req: RawWebhookRequest, now_ms: i64) -> RawWebhookResponse {
        if let Err(err) = self.signer.verify_inbound_request(&req, now_ms) {
            return RawWebhookResponse::json(401, &json!({ "errcode": 401, "errmsg": err.to_string() }));
        }
        let Ok(parsed) = serde_json::from_slice::<Value>(&req.body) else {
            return RawWebhookResponse::json(400, &json!({ "errcode": 400, "errmsg": "invalid_json" }));
        };
        let outcome = if parsed.get("outTrackId").is_some() {
            self.parser.parse_card_callback_json(&parsed, None, now_ms)
        } else {
            self.parser.parse_robot_message_json(&parsed, now_ms)
        };
        match outcome {
            Ok(DingTalkInboundOutcome::Event(ev)) => {
                let upgraded = self.record_session_and_upgrade(*ev);
                if let Some(tx) = &self.inbound_tx {
                    let _ = tx.try_send(upgraded);
                }
                RawWebhookResponse::json(200, &json!({ "errcode": 0, "errmsg": "ok" }))
            }
            Ok(_) => RawWebhookResponse::json(200, &json!({ "errcode": 0, "errmsg": "ignored" })),
            Err(err) => RawWebhookResponse::json(400, &json!({ "errcode": 400, "errmsg": err.to_string() })),
        }
    }
}
