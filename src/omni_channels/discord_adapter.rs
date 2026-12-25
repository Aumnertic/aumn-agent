use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::OmniChannelAdapter;
use super::card_ast::SignedCallbackClaims;
use super::card_discord::{DiscordCardCompiler, DiscordRenderMode};
use super::discord_ratelimit::DiscordRateLimitScheduler;
use super::discord_wire::{DISCORD_FLAG_EPHEMERAL, DiscordInboundOutcome, DiscordWireParser};
use super::envelope::{
    DeliveryReceipt, InboundEvent, OutboundAction, OutboundAttachment, OutboundTarget,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::slack_adapter::current_epoch_ms;
use super::webhook_http::{
    RawWebhookRequest, RawWebhookResponse, WebhookEndpointHandler, percent_encode_component,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordAdapterConfig {
    pub bot_token: String,
    pub application_id: String,
    pub bot_user_id: Option<String>,
    pub api_base_url: String,
    pub render_mode: DiscordRenderMode,
    /// Shared ingress bearer/proxy verification secret when behind an Ed25519 gateway verifier proxy.
    pub ingress_proxy_secret: Option<String>,
}

impl DiscordAdapterConfig {
    pub fn new(bot_token: impl Into<String>, application_id: impl Into<String>) -> Self {
        Self {
            bot_token: bot_token.into(),
            application_id: application_id.into(),
            bot_user_id: None,
            api_base_url: "https://discord.com/api/v10".into(),
            render_mode: DiscordRenderMode::ComponentsV2,
            ingress_proxy_secret: None,
        }
    }
}

/// Bounded registry mapping emitted Discord `custom_id` strings back to `SignedCallbackClaims`.
struct CustomIdCache {
    capacity: usize,
    entries: BTreeMap<String, SignedCallbackClaims>,
    order: VecDeque<String>,
}

impl CustomIdCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(256),
            entries: BTreeMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert_batch(&mut self, map: BTreeMap<String, SignedCallbackClaims>) {
        for (k, v) in map {
            if !self.entries.contains_key(&k) {
                while self.entries.len() >= self.capacity {
                    let Some(oldest) = self.order.pop_front() else { break };
                    self.entries.remove(&oldest);
                }
                self.order.push_back(k.clone());
            }
            self.entries.insert(k, v);
        }
    }

    fn snapshot(&self) -> BTreeMap<String, SignedCallbackClaims> {
        self.entries.clone()
    }
}

/// Production Discord Interactions, Components v2, Forum Threads, and per-route Rate-Limited REST adapter.
pub struct DiscordAdapter {
    cfg: DiscordAdapterConfig,
    http: Client,
    scheduler: DiscordRateLimitScheduler,
    card_compiler: DiscordCardCompiler,
    wire_parser: DiscordWireParser,
    custom_ids: Mutex<CustomIdCache>,
    inbound_tx: Option<mpsc::Sender<InboundEvent>>,
}

impl DiscordAdapter {
    pub fn new(
        cfg: DiscordAdapterConfig,
        inbound_tx: Option<mpsc::Sender<InboundEvent>>,
    ) -> OmniResult<Self> {
        if cfg.bot_token.trim().is_empty() || cfg.application_id.trim().is_empty() {
            return Err(OmniError::Configuration {
                platform: PlatformId::Discord,
                reason: "bot_token and application_id must be non-empty".into(),
            });
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("DiscordBot (https://github.com/Aumnertic/aumn-agent, 0.4.1)")
            .build()
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::Discord,
                reason: e.to_string(),
            })?;
        let card_compiler = DiscordCardCompiler::new(cfg.render_mode);
        let wire_parser = DiscordWireParser::new(cfg.bot_user_id.clone());
        Ok(Self {
            cfg,
            http,
            scheduler: DiscordRateLimitScheduler::new(),
            card_compiler,
            wire_parser,
            custom_ids: Mutex::new(CustomIdCache::new(4_096)),
            inbound_tx,
        })
    }

    pub fn rate_limiter(&self) -> &DiscordRateLimitScheduler {
        &self.scheduler
    }

    /// Create a Discord Forum Thread (`POST /channels/{forum_id}/threads`) or public message thread.
    pub async fn create_forum_or_channel_thread(
        &self,
        parent_channel_id: &str,
        thread_name: &str,
        starter_content: &str,
        auto_archive_minutes: u32,
        applied_tag_ids: &[String],
    ) -> OmniResult<String> {
        let path = format!("/channels/{parent_channel_id}/threads");
        let mut body = json!({
            "name": thread_name.chars().take(100).collect::<String>(),
            "auto_archive_duration": auto_archive_minutes,
            "message": { "content": starter_content },
        });
        if !applied_tag_ids.is_empty()
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("applied_tags".into(), json!(applied_tag_ids));
        }
        let res = self.request_json(Method::POST, &path, Some(&body), true).await?;
        res.get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| OmniError::MalformedWirePayload {
                platform: PlatformId::Discord,
                reason: "Discord thread creation response missing 'id'".into(),
            })
    }

    async fn request_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        use_bot_auth: bool,
    ) -> OmniResult<Value> {
        let permit = self.scheduler.acquire_permit(method.as_str(), path, current_epoch_ms());
        if permit.wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(permit.wait_ms.min(10_000))).await;
        }

        let url = format!(
            "{}/{}",
            self.cfg.api_base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        );
        let mut req = self.http.request(method, &url);
        if use_bot_auth {
            req = req.header("Authorization", format!("Bot {}", self.cfg.bot_token));
        }
        if let Some(payload) = body {
            req = req.json(payload);
        }

        let resp = req.send().await.map_err(|e| OmniError::Transport {
            platform: PlatformId::Discord,
            reason: e.to_string(),
        })?;

        let status = resp.status().as_u16();
        let mut hdr_map = BTreeMap::new();
        for (name, val) in resp.headers() {
            if let Ok(s) = val.to_str() {
                hdr_map.insert(name.as_str().to_ascii_lowercase(), s.to_string());
            }
        }

        let body_text = resp.text().await.map_err(|e| OmniError::Transport {
            platform: PlatformId::Discord,
            reason: e.to_string(),
        })?;

        let parsed_json: Value = if body_text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&body_text).unwrap_or(Value::Null)
        };

        let body_retry_ms = parsed_json
            .get("retry_after")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|secs| (secs * 1_000.0).ceil() as u64);

        if let Some(wait_ms) = self.scheduler.observe_response_headers(
            &permit.route_key,
            status,
            &hdr_map,
            body_retry_ms,
            current_epoch_ms(),
        ) {
            let is_global = parsed_json.get("global").and_then(Value::as_bool).unwrap_or(false);
            return Err(OmniError::RateLimited {
                platform: PlatformId::Discord,
                route: permit.route_key,
                retry_after_ms: wait_ms,
                global: is_global,
            });
        }

        if status == 401 {
            return Err(OmniError::AuthFailure {
                platform: PlatformId::Discord,
                reason: "Discord returned 401 Unauthorized".into(),
                token_expired: false,
            });
        }

        if !(200..=299).contains(&status) {
            let code = parsed_json
                .get("code")
                .and_then(Value::as_i64)
                .map(|c| c.to_string());
            return Err(OmniError::UpstreamApi {
                platform: PlatformId::Discord,
                endpoint: permit.route_key,
                status,
                error_code: code,
                body_excerpt: OmniError::sanitize_body_excerpt(&body_text, 240),
            });
        }

        Ok(parsed_json)
    }

    fn resolve_target_channel(target: &OutboundTarget) -> &str {
        // In Discord, replies inside a dedicated thread channel post directly to `root_thread_id`.
        if target.thread.topology == super::thread_context::ReplyTopology::DiscordThreadChannel
            && let Some(tid) = target.thread.root_thread_id.as_deref()
            && !tid.is_empty()
        {
            return tid;
        }
        &target.container_id
    }

    fn parse_interaction_handle(handle: &str) -> Option<(&str, &str, &str)> {
        let mut parts = handle.splitn(3, ':');
        let app_id = parts.next()?;
        let inter_id = parts.next()?;
        let token = parts.next()?;
        if app_id.is_empty() || token.is_empty() {
            return None;
        }
        Some((app_id, inter_id, token))
    }

    async fn dispatch_attachment(
        &self,
        target: &OutboundTarget,
        att: &OutboundAttachment,
    ) -> OmniResult<DeliveryReceipt> {
        let channel_id = Self::resolve_target_channel(target);
        let text = match (&att.caption, &att.external_url) {
            (Some(cap), Some(url)) => format!("{cap}\n{url}"),
            (None, Some(url)) => format!("📎 **{}**: {url}", att.filename),
            (Some(cap), None) => format!("{cap} (`{}`)", att.filename),
            (None, None) => format!("📎 `{}`", att.filename),
        };
        let path = format!("/channels/{channel_id}/messages");
        let res = self
            .request_json(Method::POST, &path, Some(&json!({ "content": text })), true)
            .await?;
        let mid = res.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
        Ok(DeliveryReceipt::single(PlatformId::Discord, channel_id, mid, current_epoch_ms()))
    }
}

#[async_trait]
impl OmniChannelAdapter for DiscordAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::Discord
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        match action {
            OutboundAction::SendText {
                target,
                text,
                disable_link_preview,
                silent_notification,
            } => {
                let mut flags = 0u64;
                if disable_link_preview {
                    flags |= 1 << 2; // SUPPRESS_EMBEDS
                }
                if silent_notification {
                    flags |= 1 << 12; // SUPPRESS_NOTIFICATIONS
                }
                if target.ephemeral_user_id.is_some() {
                    flags |= DISCORD_FLAG_EPHEMERAL;
                }

                let mut body = serde_json::Map::new();
                body.insert("content".into(), json!(text));
                if flags != 0 {
                    body.insert("flags".into(), json!(flags));
                }

                // Deferred interaction followup takes priority when an interaction token is attached.
                if let Some(token_handle) = target.interaction_token.as_deref()
                    && let Some((app_id, _, token)) = Self::parse_interaction_handle(token_handle)
                {
                    let path = format!("/webhooks/{app_id}/{token}/messages/@original");
                    let res = self
                        .request_json(Method::PATCH, &path, Some(&Value::Object(body)), false)
                        .await?;
                    let mid = res.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                    return Ok(DeliveryReceipt::single(
                        PlatformId::Discord,
                        target.container_id,
                        mid,
                        current_epoch_ms(),
                    ));
                }

                if let Value::Object(ref_fields) =
                    target.thread.encode_platform_wire_fields(PlatformId::Discord)
                {
                    for (k, v) in ref_fields {
                        body.insert(k, v);
                    }
                }
                let channel_id = Self::resolve_target_channel(&target).to_string();
                let path = format!("/channels/{channel_id}/messages");
                let res = self
                    .request_json(Method::POST, &path, Some(&Value::Object(body)), true)
                    .await?;
                let mid = res.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                Ok(DeliveryReceipt::single(PlatformId::Discord, channel_id, mid, current_epoch_ms()))
            }
            OutboundAction::EditText { edit_target, text, disable_link_preview } => {
                let mut body = json!({ "content": text });
                if disable_link_preview
                    && let Some(obj) = body.as_object_mut()
                {
                    obj.insert("flags".into(), json!(1u64 << 2));
                }
                let path = format!(
                    "/channels/{}/messages/{}",
                    edit_target.container_id, edit_target.message_id
                );
                let res = self.request_json(Method::PATCH, &path, Some(&body), true).await?;
                let mid = res.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                Ok(DeliveryReceipt::single(
                    PlatformId::Discord,
                    edit_target.container_id,
                    mid,
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendCard { target, card } => {
                let compiled = self.card_compiler.compile(&card)?;
                {
                    let mut cache = self.custom_ids.lock().unwrap_or_else(|e| e.into_inner());
                    cache.insert_batch(compiled.custom_id_registry.clone());
                }

                let mut flags = compiled.flags;
                if target.ephemeral_user_id.is_some() {
                    flags |= DISCORD_FLAG_EPHEMERAL;
                }
                let mut body = serde_json::Map::new();
                if flags != 0 {
                    body.insert("flags".into(), json!(flags));
                }
                if !compiled.embeds.is_empty() {
                    body.insert("embeds".into(), json!(compiled.embeds));
                }
                if !compiled.components.is_empty() {
                    body.insert("components".into(), json!(compiled.components));
                }

                if let Some(token_handle) = target.interaction_token.as_deref()
                    && let Some((app_id, _, token)) = Self::parse_interaction_handle(token_handle)
                {
                    let path = format!("/webhooks/{app_id}/{token}/messages/@original");
                    let res = self
                        .request_json(Method::PATCH, &path, Some(&Value::Object(body)), false)
                        .await?;
                    let mid = res.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                    return Ok(DeliveryReceipt::single(
                        PlatformId::Discord,
                        target.container_id,
                        mid,
                        current_epoch_ms(),
                    ));
                }

                let channel_id = Self::resolve_target_channel(&target).to_string();
                let path = format!("/channels/{channel_id}/messages");
                let res = self
                    .request_json(Method::POST, &path, Some(&Value::Object(body)), true)
                    .await?;
                let mid = res.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                Ok(DeliveryReceipt::single(PlatformId::Discord, channel_id, mid, current_epoch_ms()))
            }
            OutboundAction::UpdateCard { edit_target, card } => {
                let compiled = self.card_compiler.compile(&card)?;
                {
                    let mut cache = self.custom_ids.lock().unwrap_or_else(|e| e.into_inner());
                    cache.insert_batch(compiled.custom_id_registry.clone());
                }
                let mut body = serde_json::Map::new();
                if compiled.flags != 0 {
                    body.insert("flags".into(), json!(compiled.flags));
                }
                body.insert("embeds".into(), json!(compiled.embeds));
                body.insert("components".into(), json!(compiled.components));

                let path = format!(
                    "/channels/{}/messages/{}",
                    edit_target.container_id, edit_target.message_id
                );
                let res = self
                    .request_json(Method::PATCH, &path, Some(&Value::Object(body)), true)
                    .await?;
                let mid = res.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                Ok(DeliveryReceipt::single(
                    PlatformId::Discord,
                    edit_target.container_id,
                    mid,
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendAttachment { target, attachment } => {
                self.dispatch_attachment(&target, &attachment).await
            }
            OutboundAction::DeleteMessage { edit_target } => {
                let path = format!(
                    "/channels/{}/messages/{}",
                    edit_target.container_id, edit_target.message_id
                );
                self.request_json(Method::DELETE, &path, None, true).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Discord,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::AddReaction { edit_target, emoji } => {
                let encoded = percent_encode_component(&emoji);
                let path = format!(
                    "/channels/{}/messages/{}/reactions/{encoded}/@me",
                    edit_target.container_id, edit_target.message_id
                );
                self.request_json(Method::PUT, &path, None, true).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Discord,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendTypingIndicator { target } => {
                let channel_id = Self::resolve_target_channel(&target).to_string();
                let path = format!("/channels/{channel_id}/typing");
                self.request_json(Method::POST, &path, None, true).await?;
                Ok(DeliveryReceipt::single(PlatformId::Discord, channel_id, None, current_epoch_ms()))
            }
            OutboundAction::AcknowledgeCallback { target, ack } => {
                if let Some(token_handle) = target.interaction_token.as_deref()
                    && let Some((_, inter_id, token)) = Self::parse_interaction_handle(token_handle)
                {
                    let ack_body =
                        DiscordWireParser::build_interaction_ack_payload(&ack, &self.card_compiler)?;
                    let path = format!("/interactions/{inter_id}/{token}/callback");
                    self.request_json(Method::POST, &path, Some(&ack_body), false).await?;
                }
                Ok(DeliveryReceipt::single(
                    PlatformId::Discord,
                    target.container_id,
                    None,
                    current_epoch_ms(),
                ))
            }
        }
    }

    async fn health_check(&self) -> OmniResult<()> {
        let _ = self.request_json(Method::GET, "/users/@me", None, true).await?;
        Ok(())
    }
}

#[async_trait]
impl WebhookEndpointHandler for DiscordAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::Discord
    }

    async fn handle_request(&self, req: RawWebhookRequest, now_ms: i64) -> RawWebhookResponse {
        if let Some(expected_secret) = &self.cfg.ingress_proxy_secret {
            let provided = req.header("x-omni-proxy-secret").unwrap_or("");
            if !super::card_ast::constant_time_eq(provided.as_bytes(), expected_secret.as_bytes()) {
                return RawWebhookResponse::json(401, &json!({ "error": "invalid_ingress_secret" }));
            }
        }

        let Ok(root) = serde_json::from_slice::<Value>(&req.body) else {
            return RawWebhookResponse::json(400, &json!({ "error": "invalid_json" }));
        };

        let lookup = self
            .custom_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot();

        match self.wire_parser.parse_interaction(&root, &lookup, now_ms) {
            Ok(DiscordInboundOutcome::PingPong) => {
                RawWebhookResponse::json(200, &json!({ "type": 1 }))
            }
            Ok(DiscordInboundOutcome::Interaction { event, immediate_ack_json }) => {
                if let Some(tx) = &self.inbound_tx {
                    let _ = tx.try_send(*event);
                }
                RawWebhookResponse::json(200, &immediate_ack_json)
            }
            Ok(DiscordInboundOutcome::GatewayMessage(event)) => {
                if let Some(tx) = &self.inbound_tx {
                    let _ = tx.try_send(*event);
                }
                RawWebhookResponse::empty(202)
            }
            Ok(DiscordInboundOutcome::IgnoredBotMessage) => RawWebhookResponse::empty(204),
            Err(err) => RawWebhookResponse::json(400, &json!({ "error": err.to_string() })),
        }
    }
}
