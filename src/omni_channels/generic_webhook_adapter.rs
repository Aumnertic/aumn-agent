use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::sync::mpsc;

use super::OmniChannelAdapter;
use super::card_ast::constant_time_eq;
use super::card_plaintext::PlainTextCardCompiler;
use super::envelope::{
    AttachmentDescriptor, CardActionCallback, CommandInvocation, ConversationScope,
    DeliveryReceipt, InboundEvent, InboundPayload, MediaModality, OutboundAction, ScopeKind,
    SenderProfile,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::slack_adapter::current_epoch_ms;
use super::thread_context::ThreadContextIr;
use super::webhook_http::{RawWebhookRequest, RawWebhookResponse, WebhookEndpointHandler, decode_hex_bytes};

type HmacSha256 = Hmac<Sha256>;

/// Cryptographic signature scheme used by the Generic Signed Webhook / REST Chat API adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookSignatureScheme {
    /// `X-Omni-Timestamp: <unix_sec>` + `X-Omni-Signature: sha256=<hmac_hex("{ts}.{body}")>`
    OmniTimestampHmacV1,
    /// `X-Webhook-Signature: t=<unix_sec>,v1=<hmac_hex("{ts}.{body}")>` (Stripe / Svix convention)
    StripeV1Header,
    /// `X-Hub-Signature-256: sha256=<hmac_hex(body)>` (GitHub / AstrBot / Gitea convention)
    HubSha256BodyOnly,
    /// `Authorization: Bearer <shared_secret>`
    BearerSecret,
}

/// Declarative dot-path mapping allowing third-party webhooks (n8n, Dify, HomeAssistant, custom apps)
/// to feed into `InboundEvent` without writing custom Rust glue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookFieldMapping {
    pub event_id_path: String,
    pub message_id_path: String,
    pub sender_id_path: String,
    pub sender_name_path: String,
    pub container_id_path: String,
    pub thread_id_path: String,
    pub text_path: String,
    pub command_path: String,
    pub card_action_id_path: String,
    pub card_id_path: String,
    pub timestamp_ms_path: String,
}

impl Default for WebhookFieldMapping {
    fn default() -> Self {
        Self {
            event_id_path: "event_id".into(),
            message_id_path: "message_id".into(),
            sender_id_path: "sender.id".into(),
            sender_name_path: "sender.name".into(),
            container_id_path: "conversation.id".into(),
            thread_id_path: "conversation.thread_id".into(),
            text_path: "message.text".into(),
            command_path: "command.name".into(),
            card_action_id_path: "action.action_id".into(),
            card_id_path: "action.card_id".into(),
            timestamp_ms_path: "timestamp_ms".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenericWebhookConfig {
    pub shared_secret: String,
    pub signature_scheme: WebhookSignatureScheme,
    /// Optional outbound callback endpoint URL where bot responses/cards/edits are POSTed.
    pub outbound_callback_url: Option<String>,
    pub max_signature_skew_seconds: i64,
    pub mapping: WebhookFieldMapping,
    /// Buffer outbound messages per `container_id` for embedded web-chat HTTP polling clients.
    pub retain_outbox_per_conversation: usize,
}

impl GenericWebhookConfig {
    pub fn new(shared_secret: impl Into<String>, scheme: WebhookSignatureScheme) -> Self {
        Self {
            shared_secret: shared_secret.into(),
            signature_scheme: scheme,
            outbound_callback_url: None,
            max_signature_skew_seconds: 300,
            mapping: WebhookFieldMapping::default(),
            retain_outbox_per_conversation: 64,
        }
    }
}

/// Outbound REST Chat envelope emitted to `outbound_callback_url` and buffered in the local outbox.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboundRestChatEnvelope {
    pub delivery_id: String,
    pub operation: String,
    pub container_id: String,
    pub target_message_id: Option<String>,
    pub thread_id: Option<String>,
    pub text: Option<String>,
    pub universal_card: Option<Value>,
    pub fallback_text: Option<String>,
    pub emitted_at_ms: i64,
}

/// Generic Signed Webhook & Embeddable REST Chat API Adapter.
pub struct GenericWebhookAdapter {
    cfg: GenericWebhookConfig,
    http: Client,
    outbox: Mutex<HashMap<String, VecDeque<OutboundRestChatEnvelope>>>,
    seq: std::sync::atomic::AtomicU64,
    inbound_tx: Option<mpsc::Sender<InboundEvent>>,
}

impl GenericWebhookAdapter {
    pub fn new(
        cfg: GenericWebhookConfig,
        inbound_tx: Option<mpsc::Sender<InboundEvent>>,
    ) -> OmniResult<Self> {
        if cfg.shared_secret.trim().is_empty() {
            return Err(OmniError::Configuration {
                platform: PlatformId::GenericWebhook,
                reason: "shared_secret must be non-empty".into(),
            });
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::GenericWebhook,
                reason: e.to_string(),
            })?;
        Ok(Self {
            cfg,
            http,
            outbox: Mutex::new(HashMap::new()),
            seq: std::sync::atomic::AtomicU64::new(1),
            inbound_tx,
        })
    }

    /// Compute outbound signature header name and value for `(timestamp_sec, raw_body)`.
    pub fn sign_payload(&self, timestamp_sec: i64, raw_body: &[u8]) -> (String, String) {
        match self.cfg.signature_scheme {
            WebhookSignatureScheme::OmniTimestampHmacV1 => {
                let hex = hmac_hex(
                    self.cfg.shared_secret.as_bytes(),
                    &[format!("{timestamp_sec}.").as_bytes(), raw_body],
                );
                ("x-omni-signature".into(), format!("sha256={hex}"))
            }
            WebhookSignatureScheme::StripeV1Header => {
                let hex = hmac_hex(
                    self.cfg.shared_secret.as_bytes(),
                    &[format!("{timestamp_sec}.").as_bytes(), raw_body],
                );
                ("x-webhook-signature".into(), format!("t={timestamp_sec},v1={hex}"))
            }
            WebhookSignatureScheme::HubSha256BodyOnly => {
                let hex = hmac_hex(self.cfg.shared_secret.as_bytes(), &[raw_body]);
                ("x-hub-signature-256".into(), format!("sha256={hex}"))
            }
            WebhookSignatureScheme::BearerSecret => (
                "authorization".into(),
                format!("Bearer {}", self.cfg.shared_secret),
            ),
        }
    }

    pub fn verify_inbound_signature(&self, req: &RawWebhookRequest, now_ms: i64) -> OmniResult<()> {
        let secret = self.cfg.shared_secret.as_bytes();
        let now_sec = now_ms / 1_000;

        match self.cfg.signature_scheme {
            WebhookSignatureScheme::OmniTimestampHmacV1 => {
                let ts_raw = req.header("x-omni-timestamp").ok_or_else(|| OmniError::SignatureMismatch {
                    platform: PlatformId::GenericWebhook,
                    detail: "missing X-Omni-Timestamp".into(),
                })?;
                let ts_sec = ts_raw.trim().parse::<i64>().map_err(|_| OmniError::SignatureMismatch {
                    platform: PlatformId::GenericWebhook,
                    detail: "invalid X-Omni-Timestamp".into(),
                })?;
                let skew = (now_sec - ts_sec).abs();
                if skew > self.cfg.max_signature_skew_seconds {
                    return Err(OmniError::ReplayRejected {
                        platform: PlatformId::GenericWebhook,
                        skew_seconds: skew,
                        event_id: None,
                    });
                }
                let sig_hdr = req
                    .header("x-omni-signature")
                    .and_then(|s| s.trim().strip_prefix("sha256="))
                    .ok_or_else(|| OmniError::SignatureMismatch {
                        platform: PlatformId::GenericWebhook,
                        detail: "missing X-Omni-Signature sha256=<hex>".into(),
                    })?;
                verify_hmac_hex(secret, &[format!("{ts_sec}.").as_bytes(), &req.body], sig_hdr)
            }
            WebhookSignatureScheme::StripeV1Header => {
                let hdr = req
                    .header("x-webhook-signature")
                    .or_else(|| req.header("stripe-signature"))
                    .ok_or_else(|| OmniError::SignatureMismatch {
                        platform: PlatformId::GenericWebhook,
                        detail: "missing X-Webhook-Signature / Stripe-Signature".into(),
                    })?;
                let mut ts_opt: Option<i64> = None;
                let mut v1_hex: Option<&str> = None;
                for kv in hdr.split(',') {
                    if let Some((k, v)) = kv.trim().split_once('=') {
                        match k.trim() {
                            "t" => ts_opt = v.trim().parse::<i64>().ok(),
                            "v1" => v1_hex = Some(v.trim()),
                            _ => {}
                        }
                    }
                }
                let ts_sec = ts_opt.ok_or_else(|| OmniError::SignatureMismatch {
                    platform: PlatformId::GenericWebhook,
                    detail: "missing t=<epoch> in StripeV1 signature header".into(),
                })?;
                let skew = (now_sec - ts_sec).abs();
                if skew > self.cfg.max_signature_skew_seconds {
                    return Err(OmniError::ReplayRejected {
                        platform: PlatformId::GenericWebhook,
                        skew_seconds: skew,
                        event_id: None,
                    });
                }
                let sig_hex = v1_hex.ok_or_else(|| OmniError::SignatureMismatch {
                    platform: PlatformId::GenericWebhook,
                    detail: "missing v1=<hex> in StripeV1 signature header".into(),
                })?;
                verify_hmac_hex(secret, &[format!("{ts_sec}.").as_bytes(), &req.body], sig_hex)
            }
            WebhookSignatureScheme::HubSha256BodyOnly => {
                let sig_hex = req
                    .header("x-hub-signature-256")
                    .and_then(|s| s.trim().strip_prefix("sha256="))
                    .ok_or_else(|| OmniError::SignatureMismatch {
                        platform: PlatformId::GenericWebhook,
                        detail: "missing X-Hub-Signature-256 sha256=<hex>".into(),
                    })?;
                verify_hmac_hex(secret, &[&req.body], sig_hex)
            }
            WebhookSignatureScheme::BearerSecret => {
                let provided = req
                    .header("authorization")
                    .and_then(|s| s.trim().strip_prefix("Bearer "))
                    .unwrap_or("");
                if !constant_time_eq(provided.trim().as_bytes(), secret) {
                    return Err(OmniError::SignatureMismatch {
                        platform: PlatformId::GenericWebhook,
                        detail: "Bearer token mismatch".into(),
                    });
                }
                Ok(())
            }
        }
    }

    /// Normalize an arbitrary JSON webhook payload using `WebhookFieldMapping` or native `InboundEvent` JSON.
    pub fn parse_inbound_json(&self, root: &Value, fallback_now_ms: i64) -> OmniResult<InboundEvent> {
        // Fast path: caller sent a canonical `InboundEvent` wire document directly.
        if root.get("event_uid").is_some()
            && root.get("sender").is_some()
            && root.get("scope").is_some()
            && root.get("payload").is_some()
        {
            let mut ev: InboundEvent = serde_json::from_value(root.clone())?;
            ev.validate()?;
            if ev.event_uid.trim().is_empty() {
                ev.event_uid = InboundEvent::compute_dedup_fingerprint(
                    ev.platform,
                    &ev.platform_event_id,
                    &ev.sender.platform_user_id,
                    ev.timestamp_ms,
                );
            }
            return Ok(ev);
        }

        let m = &self.cfg.mapping;
        let sender_id = resolve_json_str(root, &m.sender_id_path)
            .or_else(|| resolve_json_str(root, "user_id"))
            .ok_or_else(|| OmniError::MalformedWirePayload {
                platform: PlatformId::GenericWebhook,
                reason: format!("missing sender_id at '{}'", m.sender_id_path),
            })?;
        let container_id = resolve_json_str(root, &m.container_id_path)
            .or_else(|| resolve_json_str(root, "channel_id"))
            .unwrap_or_else(|| sender_id.clone());

        let event_id = resolve_json_str(root, &m.event_id_path).unwrap_or_default();
        let message_id = resolve_json_str(root, &m.message_id_path);
        let timestamp_ms = resolve_json_value(root, &m.timestamp_ms_path)
            .and_then(Value::as_i64)
            .filter(|&t| t > 0)
            .unwrap_or(fallback_now_ms);

        let mut sender = SenderProfile::new(PlatformId::GenericWebhook, sender_id);
        sender.display_name = resolve_json_str(root, &m.sender_name_path);

        let is_group = resolve_json_str(root, "conversation.kind")
            .is_some_and(|k| matches!(k.as_str(), "group" | "channel"));
        let mut scope = ConversationScope::channel(
            PlatformId::GenericWebhook,
            if is_group { ScopeKind::GroupChat } else { ScopeKind::DirectMessage },
            container_id,
        );
        scope.bot_mentioned = true;

        let thread = match resolve_json_str(root, &m.thread_id_path) {
            Some(tid) if !tid.is_empty() => ThreadContextIr {
                topology: super::thread_context::ReplyTopology::FlatQuoteReply,
                root_thread_id: Some(tid.clone()),
                parent_message_id: Some(tid),
                ..ThreadContextIr::unthreaded()
            },
            _ => ThreadContextIr::unthreaded(),
        };

        let payload = if let Some(action_id) = resolve_json_str(root, &m.card_action_id_path) {
            let mut state_payload = BTreeMap::new();
            if let Some(params_obj) = resolve_json_value(root, "action.params").and_then(Value::as_object) {
                for (k, v) in params_obj {
                    if let Some(s) = v.as_str() {
                        state_payload.insert(k.clone(), s.to_string());
                    }
                }
            }
            InboundPayload::CardAction(CardActionCallback {
                action_id,
                card_id: resolve_json_str(root, &m.card_id_path),
                selected_values: Vec::new(),
                state_payload,
                signed_token: resolve_json_str(root, "action.signed_token"),
                source_message_id: message_id.clone(),
                interaction_token: None,
                response_url: resolve_json_str(root, "response_url"),
            })
        } else if let Some(cmd_name) = resolve_json_str(root, &m.command_path) {
            InboundPayload::Command(CommandInvocation {
                command_name: cmd_name,
                raw_args: resolve_json_str(root, "command.args").unwrap_or_default(),
                parsed_options: BTreeMap::new(),
                response_url: resolve_json_str(root, "response_url"),
                interaction_token: None,
            })
        } else {
            let text = resolve_json_str(root, &m.text_path)
                .or_else(|| resolve_json_str(root, "text"))
                .unwrap_or_default();
            let attachments = parse_generic_attachments(root.get("attachments"));
            InboundPayload::Message {
                text,
                raw_markup_text: None,
                mentions: Vec::new(),
                attachments,
            }
        };

        let event_uid = InboundEvent::compute_dedup_fingerprint(
            PlatformId::GenericWebhook,
            &event_id,
            &sender.platform_user_id,
            timestamp_ms,
        );

        Ok(InboundEvent {
            event_uid,
            platform: PlatformId::GenericWebhook,
            platform_event_id: event_id,
            platform_message_id: message_id,
            timestamp_ms,
            sender,
            scope,
            thread,
            payload,
            raw_attributes: BTreeMap::new(),
        })
    }

    /// Drain buffered outbound envelopes for embedded REST chat polling clients.
    pub fn drain_conversation_outbox(&self, container_id: &str) -> Vec<OutboundRestChatEnvelope> {
        let mut guard = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .remove(container_id)
            .map(|dq| dq.into_iter().collect())
            .unwrap_or_default()
    }

    fn next_delivery_id(&self) -> String {
        let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("gw-msg-{}-{n}", current_epoch_ms())
    }

    async fn emit_envelope(
        &self,
        method: Method,
        override_url: Option<&str>,
        env: OutboundRestChatEnvelope,
    ) -> OmniResult<DeliveryReceipt> {
        if self.cfg.retain_outbox_per_conversation > 0 {
            let mut guard = self.outbox.lock().unwrap_or_else(|e| e.into_inner());
            let q = guard.entry(env.container_id.clone()).or_default();
            while q.len() >= self.cfg.retain_outbox_per_conversation {
                q.pop_front();
            }
            q.push_back(env.clone());
        }

        if let Some(url) = override_url.or(self.cfg.outbound_callback_url.as_deref()) {
            let raw_bytes = serde_json::to_vec(&env)?;
            let ts_sec = env.emitted_at_ms / 1_000;
            let (sig_hdr, sig_val) = self.sign_payload(ts_sec, &raw_bytes);

            let resp = self
                .http
                .request(method, url)
                .header("content-type", "application/json")
                .header("x-omni-timestamp", ts_sec.to_string())
                .header(sig_hdr, sig_val)
                .body(raw_bytes)
                .send()
                .await
                .map_err(|e| OmniError::Transport {
                    platform: PlatformId::GenericWebhook,
                    reason: e.to_string(),
                })?;
            let status = resp.status().as_u16();
            if status == 429 {
                let retry_ms = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(OmniError::parse_retry_after_header)
                    .unwrap_or(1_500);
                return Err(OmniError::RateLimited {
                    platform: PlatformId::GenericWebhook,
                    route: url.to_string(),
                    retry_after_ms: retry_ms,
                    global: false,
                });
            }
            if !(200..=299).contains(&status) {
                let body = resp.text().await.unwrap_or_default();
                return Err(OmniError::UpstreamApi {
                    platform: PlatformId::GenericWebhook,
                    endpoint: url.to_string(),
                    status,
                    error_code: None,
                    body_excerpt: OmniError::sanitize_body_excerpt(&body, 240),
                });
            }
        }

        Ok(DeliveryReceipt::single(
            PlatformId::GenericWebhook,
            env.container_id,
            Some(env.delivery_id),
            env.emitted_at_ms,
        ))
    }
}

impl OutboundRestChatEnvelope {
    fn simple(delivery_id: String, operation: &str, container_id: String, now_ms: i64) -> Self {
        Self {
            delivery_id,
            operation: operation.into(),
            container_id,
            target_message_id: None,
            thread_id: None,
            text: None,
            universal_card: None,
            fallback_text: None,
            emitted_at_ms: now_ms,
        }
    }
}

#[async_trait]
impl OmniChannelAdapter for GenericWebhookAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::GenericWebhook
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        let now = current_epoch_ms();
        match action {
            OutboundAction::SendText { target, text, .. } => {
                let mut env = OutboundRestChatEnvelope::simple(self.next_delivery_id(), "send_text", target.container_id, now);
                env.thread_id = target.thread.root_thread_id.or(target.thread.parent_message_id);
                env.text = Some(text);
                self.emit_envelope(Method::POST, target.response_url.as_deref(), env).await
            }
            OutboundAction::EditText { edit_target, text, .. } => {
                let mut env = OutboundRestChatEnvelope::simple(edit_target.message_id.clone(), "edit_text", edit_target.container_id, now);
                env.target_message_id = Some(edit_target.message_id);
                env.text = Some(text);
                self.emit_envelope(Method::PATCH, None, env).await
            }
            OutboundAction::SendCard { target, card } => {
                let plain = PlainTextCardCompiler::new(false).compile(&card)?;
                let mut env = OutboundRestChatEnvelope::simple(self.next_delivery_id(), "send_card", target.container_id, now);
                env.thread_id = target.thread.root_thread_id.or(target.thread.parent_message_id);
                env.universal_card = Some(serde_json::to_value(&card)?);
                env.fallback_text = Some(plain.rendered_text);
                self.emit_envelope(Method::POST, target.response_url.as_deref(), env).await
            }
            OutboundAction::UpdateCard { edit_target, card } => {
                let plain = PlainTextCardCompiler::new(false).compile(&card)?;
                let mut env = OutboundRestChatEnvelope::simple(edit_target.message_id.clone(), "update_card", edit_target.container_id, now);
                env.target_message_id = Some(edit_target.message_id);
                env.universal_card = Some(serde_json::to_value(&card)?);
                env.fallback_text = Some(plain.rendered_text);
                self.emit_envelope(Method::PATCH, None, env).await
            }
            OutboundAction::DeleteMessage { edit_target } => {
                let mut env = OutboundRestChatEnvelope::simple(edit_target.message_id.clone(), "delete_message", edit_target.container_id, now);
                env.target_message_id = Some(edit_target.message_id);
                self.emit_envelope(Method::DELETE, None, env).await
            }
            OutboundAction::SendAttachment { target, attachment } => {
                let mut env = OutboundRestChatEnvelope::simple(self.next_delivery_id(), "send_attachment", target.container_id, now);
                env.thread_id = target.thread.root_thread_id;
                env.text = attachment.caption;
                env.universal_card = Some(json!({
                    "filename": attachment.filename,
                    "mime_type": attachment.mime_type,
                    "external_url": attachment.external_url,
                }));
                self.emit_envelope(Method::POST, target.response_url.as_deref(), env).await
            }
            OutboundAction::AddReaction { edit_target, emoji } => {
                let mut env = OutboundRestChatEnvelope::simple(self.next_delivery_id(), "add_reaction", edit_target.container_id, now);
                env.target_message_id = Some(edit_target.message_id);
                env.text = Some(emoji);
                self.emit_envelope(Method::POST, None, env).await
            }
            OutboundAction::SendTypingIndicator { target } => {
                Ok(DeliveryReceipt::single(PlatformId::GenericWebhook, target.container_id, None, now))
            }
            OutboundAction::AcknowledgeCallback { target, ack } => {
                let mut env = OutboundRestChatEnvelope::simple(self.next_delivery_id(), "ack_callback", target.container_id, now);
                env.text = ack.toast_notice;
                env.universal_card = ack.replacement_card.and_then(|c| serde_json::to_value(c).ok());
                self.emit_envelope(Method::POST, target.response_url.as_deref(), env).await
            }
        }
    }
}

#[async_trait]
impl WebhookEndpointHandler for GenericWebhookAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::GenericWebhook
    }

    async fn handle_request(&self, req: RawWebhookRequest, now_ms: i64) -> RawWebhookResponse {
        if let Err(err) = self.verify_inbound_signature(&req, now_ms) {
            return RawWebhookResponse::json(401, &json!({ "ok": false, "error": err.to_string() }));
        }

        // Allow embedded web-chat clients to poll `GET /webhooks/generic?container_id=...`.
        if req.method == "GET" {
            let cid = req.query_params.get("container_id").map(String::as_str).unwrap_or("");
            let drained = self.drain_conversation_outbox(cid);
            return RawWebhookResponse::json(200, &json!({ "ok": true, "messages": drained }));
        }

        let Ok(root) = serde_json::from_slice::<Value>(&req.body) else {
            return RawWebhookResponse::json(400, &json!({ "ok": false, "error": "invalid_json" }));
        };

        match self.parse_inbound_json(&root, now_ms) {
            Ok(ev) => {
                let uid = ev.event_uid.clone();
                if let Some(tx) = &self.inbound_tx {
                    let _ = tx.try_send(ev);
                }
                RawWebhookResponse::json(202, &json!({ "ok": true, "event_uid": uid }))
            }
            Err(err) => RawWebhookResponse::json(400, &json!({ "ok": false, "error": err.to_string() })),
        }
    }
}

fn hmac_hex(secret: &[u8], chunks: &[&[u8]]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts arbitrary key lengths");
    for c in chunks {
        mac.update(c);
    }
    let bytes = mac.finalize().into_bytes();
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn verify_hmac_hex(secret: &[u8], chunks: &[&[u8]], provided_hex: &str) -> OmniResult<()> {
    let provided = decode_hex_bytes(provided_hex).ok_or_else(|| OmniError::SignatureMismatch {
        platform: PlatformId::GenericWebhook,
        detail: "signature header is not valid hex".into(),
    })?;
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts arbitrary key lengths");
    for c in chunks {
        mac.update(c);
    }
    let expected = mac.finalize().into_bytes();
    if !constant_time_eq(&provided, &expected) {
        return Err(OmniError::SignatureMismatch {
            platform: PlatformId::GenericWebhook,
            detail: "HMAC-SHA256 webhook signature mismatch".into(),
        });
    }
    Ok(())
}

pub fn resolve_json_value<'a>(root: &'a Value, dot_path: &str) -> Option<&'a Value> {
    if dot_path.trim().is_empty() {
        return None;
    }
    let mut cursor = root;
    for part in dot_path.split('.') {
        if let Ok(idx) = part.parse::<usize>() {
            cursor = cursor.get(idx)?;
        } else {
            cursor = cursor.get(part)?;
        }
    }
    Some(cursor)
}

pub fn resolve_json_str(root: &Value, dot_path: &str) -> Option<String> {
    match resolve_json_value(root, dot_path)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_generic_attachments(val: Option<&Value>) -> Vec<AttachmentDescriptor> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let filename = item
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("attachment")
            .to_string();
        let mime = item
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_string();
        out.push(AttachmentDescriptor {
            attachment_id: item
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("gw_att_{idx}")),
            filename,
            modality: MediaModality::from_mime(&mime),
            mime_type: mime,
            size_bytes: item.get("size_bytes").and_then(Value::as_u64),
            source_url: item.get("url").and_then(Value::as_str).map(ToOwned::to_owned),
            platform_file_key: None,
            sha256_hex: item.get("sha256").and_then(Value::as_str).map(ToOwned::to_owned),
            width: None,
            height: None,
            duration_ms: None,
            requires_authenticated_fetch: false,
        });
    }
    out
}
