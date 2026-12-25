use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::OmniChannelAdapter;
use super::card_slack::{SlackBlockKitCompiler, commonmark_to_slack_mrkdwn};
use super::envelope::{
    CallbackAck, DeliveryReceipt, InboundEvent, OutboundAction, OutboundAttachment,
    OutboundEditTarget, OutboundTarget,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::slack_crypto_wire::{SlackInboundOutcome, SlackSignatureVerifier, SlackWireParser};
use super::webhook_http::{RawWebhookRequest, RawWebhookResponse, WebhookEndpointHandler};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlackAdapterConfig {
    pub bot_token: String,
    pub signing_secret: String,
    pub bot_user_id: Option<String>,
    pub api_base_url: String,
    pub max_signature_skew_seconds: i64,
    pub per_channel_min_interval_ms: u64,
}

impl SlackAdapterConfig {
    pub fn new(bot_token: impl Into<String>, signing_secret: impl Into<String>) -> Self {
        Self {
            bot_token: bot_token.into(),
            signing_secret: signing_secret.into(),
            bot_user_id: None,
            api_base_url: "https://slack.com/api".into(),
            max_signature_skew_seconds: 300,
            per_channel_min_interval_ms: 1_000,
        }
    }
}

/// Per-channel Slack Tier-3 / chat.postMessage pacing tracker respecting `Retry-After`.
#[derive(Default)]
struct SlackPacingState {
    channel_next_allowed_ms: HashMap<String, i64>,
    global_blocked_until_ms: i64,
}

impl SlackPacingState {
    fn reserve_slot(&mut self, channel: &str, now_ms: i64, min_interval_ms: u64) -> u64 {
        let earliest = self
            .channel_next_allowed_ms
            .get(channel)
            .copied()
            .unwrap_or(0)
            .max(self.global_blocked_until_ms);
        let wait_ms = if earliest > now_ms { (earliest - now_ms) as u64 } else { 0 };
        let dispatch_at = now_ms.max(earliest);
        self.channel_next_allowed_ms
            .insert(channel.to_string(), dispatch_at + min_interval_ms as i64);
        wait_ms
    }

    fn record_retry_after(&mut self, channel: Option<&str>, now_ms: i64, retry_after_ms: u64) {
        let until = now_ms.saturating_add(retry_after_ms as i64);
        if let Some(ch) = channel {
            let entry = self.channel_next_allowed_ms.entry(ch.to_string()).or_insert(0);
            *entry = (*entry).max(until);
        } else {
            self.global_blocked_until_ms = self.global_blocked_until_ms.max(until);
        }
    }
}

/// Production Slack Events API, Interactive Block Kit, and Web API v2 adapter.
pub struct SlackAdapter {
    cfg: SlackAdapterConfig,
    http: Client,
    verifier: SlackSignatureVerifier,
    parser: SlackWireParser,
    pacing: Mutex<SlackPacingState>,
    inbound_tx: Option<mpsc::Sender<InboundEvent>>,
}

impl SlackAdapter {
    pub fn new(
        cfg: SlackAdapterConfig,
        inbound_tx: Option<mpsc::Sender<InboundEvent>>,
    ) -> OmniResult<Self> {
        if cfg.bot_token.trim().is_empty() || cfg.signing_secret.trim().is_empty() {
            return Err(OmniError::Configuration {
                platform: PlatformId::Slack,
                reason: "bot_token and signing_secret must be non-empty".into(),
            });
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::Slack,
                reason: e.to_string(),
            })?;
        let verifier = SlackSignatureVerifier::new(&cfg.signing_secret, cfg.max_signature_skew_seconds);
        let parser = SlackWireParser::new(cfg.bot_user_id.clone());
        Ok(Self {
            cfg,
            http,
            verifier,
            parser,
            pacing: Mutex::new(SlackPacingState::default()),
            inbound_tx,
        })
    }

    pub fn verifier(&self) -> &SlackSignatureVerifier {
        &self.verifier
    }

    pub fn build_post_message_payload(
        target: &OutboundTarget,
        mrkdwn_text: &str,
        blocks: Option<Vec<Value>>,
        unfurl_links: bool,
    ) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("channel".into(), json!(target.container_id));
        obj.insert("text".into(), json!(mrkdwn_text));
        obj.insert("mrkdwn".into(), json!(true));
        obj.insert("unfurl_links".into(), json!(unfurl_links));
        if let Some(blk) = blocks {
            obj.insert("blocks".into(), Value::Array(blk));
        }
        if let Some(ephemeral_uid) = &target.ephemeral_user_id {
            obj.insert("user".into(), json!(ephemeral_uid));
        }
        if let Value::Object(thread_fields) = target.thread.encode_platform_wire_fields(PlatformId::Slack) {
            for (k, v) in thread_fields {
                obj.insert(k, v);
            }
        }
        Value::Object(obj)
    }

    async fn call_slack_api(
        &self,
        method_name: &str,
        channel_hint: Option<&str>,
        payload: &Value,
    ) -> OmniResult<Value> {
        let now_ms = current_epoch_ms();
        let wait_ms = if let Some(ch) = channel_hint {
            let mut guard = self.pacing.lock().unwrap_or_else(|e| e.into_inner());
            guard.reserve_slot(ch, now_ms, self.cfg.per_channel_min_interval_ms)
        } else {
            0
        };
        if wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(wait_ms.min(5_000))).await;
        }

        let url = format!("{}/{method_name}", self.cfg.api_base_url.trim_end_matches('/'));
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.bot_token)
            .json(payload)
            .send()
            .await
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::Slack,
                reason: e.to_string(),
            })?;

        let status = resp.status().as_u16();
        let retry_after_hdr = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(OmniError::parse_retry_after_header);

        let body_text = resp.text().await.map_err(|e| OmniError::Transport {
            platform: PlatformId::Slack,
            reason: e.to_string(),
        })?;

        if status == 429 {
            let delay = retry_after_hdr.unwrap_or(1_500);
            let mut guard = self.pacing.lock().unwrap_or_else(|e| e.into_inner());
            guard.record_retry_after(channel_hint, current_epoch_ms(), delay);
            return Err(OmniError::RateLimited {
                platform: PlatformId::Slack,
                route: method_name.to_string(),
                retry_after_ms: delay,
                global: channel_hint.is_none(),
            });
        }

        if !(200..=299).contains(&status) {
            return Err(OmniError::UpstreamApi {
                platform: PlatformId::Slack,
                endpoint: method_name.to_string(),
                status,
                error_code: None,
                body_excerpt: OmniError::sanitize_body_excerpt(&body_text, 240),
            });
        }

        let parsed: Value = serde_json::from_str(&body_text)?;
        if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            let err_slug = parsed.get("error").and_then(Value::as_str).unwrap_or("unknown_error");
            if matches!(err_slug, "invalid_auth" | "token_revoked" | "token_expired" | "not_authed") {
                return Err(OmniError::AuthFailure {
                    platform: PlatformId::Slack,
                    reason: err_slug.to_string(),
                    token_expired: err_slug == "token_expired",
                });
            }
            if err_slug == "ratelimited" {
                return Err(OmniError::RateLimited {
                    platform: PlatformId::Slack,
                    route: method_name.to_string(),
                    retry_after_ms: retry_after_hdr.unwrap_or(1_500),
                    global: false,
                });
            }
            return Err(OmniError::UpstreamApi {
                platform: PlatformId::Slack,
                endpoint: method_name.to_string(),
                status: if err_slug == "invalid_blocks" { 400 } else { 200 },
                error_code: Some(err_slug.to_string()),
                body_excerpt: OmniError::sanitize_body_excerpt(&body_text, 240),
            });
        }
        Ok(parsed)
    }

    async fn upload_file_v2(
        &self,
        target: &OutboundTarget,
        attachment: &OutboundAttachment,
    ) -> OmniResult<DeliveryReceipt> {
        let raw_bytes = match &attachment.data_base64 {
            Some(b64) => STANDARD.decode(b64).map_err(|e| OmniError::MediaStaging {
                attachment_id: attachment.filename.clone(),
                reason: format!("invalid base64 attachment payload: {e}"),
            })?,
            None => {
                let link_text = format!(
                    "📎 *{}*: {}",
                    attachment.filename,
                    attachment.external_url.as_deref().unwrap_or("")
                );
                let body = Self::build_post_message_payload(target, &link_text, None, true);
                let res = self.call_slack_api("chat.postMessage", Some(&target.container_id), &body).await?;
                let ts = res.get("ts").and_then(Value::as_str).map(ToOwned::to_owned);
                return Ok(DeliveryReceipt::single(PlatformId::Slack, &target.container_id, ts, current_epoch_ms()));
            }
        };

        // Step 1: Request upload URL via Slack v2 external upload flow.
        let get_url_ep = format!(
            "{}/files.getUploadURLExternal",
            self.cfg.api_base_url.trim_end_matches('/')
        );
        let step1_resp = self
            .http
            .post(&get_url_ep)
            .bearer_auth(&self.cfg.bot_token)
            .form(&[
                ("filename", attachment.filename.as_str()),
                ("length", &raw_bytes.len().to_string()),
            ])
            .send()
            .await
            .map_err(|e| OmniError::Transport { platform: PlatformId::Slack, reason: e.to_string() })?;
        let step1_json: Value = step1_resp
            .json()
            .await
            .map_err(|e| OmniError::Transport { platform: PlatformId::Slack, reason: e.to_string() })?;
        let upload_url = step1_json
            .get("upload_url")
            .and_then(Value::as_str)
            .ok_or_else(|| OmniError::MediaStaging {
                attachment_id: attachment.filename.clone(),
                reason: format!("files.getUploadURLExternal failed: {step1_json}"),
            })?;
        let file_id = step1_json
            .get("file_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        // Step 2: Upload raw bytes directly to presigned URL.
        self.http
            .post(upload_url)
            .header("content-type", &attachment.mime_type)
            .body(raw_bytes)
            .send()
            .await
            .map_err(|e| OmniError::Transport { platform: PlatformId::Slack, reason: e.to_string() })?;

        // Step 3: Complete external upload and share into target channel / thread.
        let mut complete_body = json!({
            "files": [{ "id": file_id, "title": attachment.filename }],
            "channel_id": target.container_id,
        });
        if let Some(cap) = &attachment.caption
            && let Some(obj) = complete_body.as_object_mut()
        {
            obj.insert("initial_comment".into(), json!(cap));
        }
        if let Some(thread_ts) = target.thread.root_thread_id.as_deref()
            && let Some(obj) = complete_body.as_object_mut()
        {
            obj.insert("thread_ts".into(), json!(thread_ts));
        }

        self.call_slack_api("files.completeUploadExternal", Some(&target.container_id), &complete_body)
            .await?;
        Ok(DeliveryReceipt::single(
            PlatformId::Slack,
            &target.container_id,
            Some(file_id),
            current_epoch_ms(),
        ))
    }

    async fn respond_via_response_url(
        &self,
        response_url: &str,
        target: &OutboundTarget,
        ack: &CallbackAck,
    ) -> OmniResult<DeliveryReceipt> {
        let payload = if let Some(card) = &ack.replacement_card {
            let compiled = SlackBlockKitCompiler::compile(card)?;
            json!({
                "replace_original": true,
                "text": compiled.text,
                "blocks": compiled.blocks,
            })
        } else {
            json!({
                "replace_original": false,
                "response_type": "ephemeral",
                "text": ack.toast_notice.as_deref().unwrap_or("Acknowledged."),
            })
        };

        let resp = self
            .http
            .post(response_url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| OmniError::Transport { platform: PlatformId::Slack, reason: e.to_string() })?;
        if !resp.status().is_success() {
            return Err(OmniError::UpstreamApi {
                platform: PlatformId::Slack,
                endpoint: "response_url".into(),
                status: resp.status().as_u16(),
                error_code: None,
                body_excerpt: "Slack response_url webhook returned non-2xx".into(),
            });
        }
        Ok(DeliveryReceipt::single(PlatformId::Slack, &target.container_id, None, current_epoch_ms()))
    }
}

#[async_trait]
impl OmniChannelAdapter for SlackAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::Slack
    }

    async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        match action {
            OutboundAction::SendText { target, text, disable_link_preview, .. } => {
                let mrkdwn = commonmark_to_slack_mrkdwn(&text);
                let method = if target.ephemeral_user_id.is_some() {
                    "chat.postEphemeral"
                } else {
                    "chat.postMessage"
                };
                let body = Self::build_post_message_payload(&target, &mrkdwn, None, !disable_link_preview);
                let res = self.call_slack_api(method, Some(&target.container_id), &body).await?;
                let ts = res
                    .get("ts")
                    .or_else(|| res.get("message_ts"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                Ok(DeliveryReceipt::single(PlatformId::Slack, target.container_id, ts, current_epoch_ms()))
            }
            OutboundAction::EditText { edit_target, text, .. } => {
                let body = json!({
                    "channel": edit_target.container_id,
                    "ts": edit_target.message_id,
                    "text": commonmark_to_slack_mrkdwn(&text),
                });
                let res = self.call_slack_api("chat.update", Some(&edit_target.container_id), &body).await?;
                let ts = res.get("ts").and_then(Value::as_str).map(ToOwned::to_owned);
                Ok(DeliveryReceipt::single(PlatformId::Slack, edit_target.container_id, ts, current_epoch_ms()))
            }
            OutboundAction::SendCard { target, card } => {
                let compiled = SlackBlockKitCompiler::compile(&card)?;
                let method = if target.ephemeral_user_id.is_some() {
                    "chat.postEphemeral"
                } else {
                    "chat.postMessage"
                };
                let body = Self::build_post_message_payload(
                    &target,
                    &compiled.text,
                    Some(compiled.blocks),
                    false,
                );
                let res = self.call_slack_api(method, Some(&target.container_id), &body).await?;
                let ts = res.get("ts").and_then(Value::as_str).map(ToOwned::to_owned);
                Ok(DeliveryReceipt::single(PlatformId::Slack, target.container_id, ts, current_epoch_ms()))
            }
            OutboundAction::UpdateCard { edit_target, card } => {
                let compiled = SlackBlockKitCompiler::compile(&card)?;
                let body = json!({
                    "channel": edit_target.container_id,
                    "ts": edit_target.message_id,
                    "text": compiled.text,
                    "blocks": compiled.blocks,
                });
                let res = self.call_slack_api("chat.update", Some(&edit_target.container_id), &body).await?;
                let ts = res.get("ts").and_then(Value::as_str).map(ToOwned::to_owned);
                Ok(DeliveryReceipt::single(PlatformId::Slack, edit_target.container_id, ts, current_epoch_ms()))
            }
            OutboundAction::SendAttachment { target, attachment } => {
                self.upload_file_v2(&target, &attachment).await
            }
            OutboundAction::DeleteMessage { edit_target: OutboundEditTarget { container_id, message_id, .. } } => {
                let body = json!({ "channel": container_id, "ts": message_id });
                self.call_slack_api("chat.delete", Some(&container_id), &body).await?;
                Ok(DeliveryReceipt::single(PlatformId::Slack, container_id, Some(message_id), current_epoch_ms()))
            }
            OutboundAction::AddReaction { edit_target, emoji } => {
                let clean_name = emoji.trim_matches(':');
                let body = json!({
                    "channel": edit_target.container_id,
                    "timestamp": edit_target.message_id,
                    "name": clean_name,
                });
                self.call_slack_api("reactions.add", Some(&edit_target.container_id), &body).await?;
                Ok(DeliveryReceipt::single(
                    PlatformId::Slack,
                    edit_target.container_id,
                    Some(edit_target.message_id),
                    current_epoch_ms(),
                ))
            }
            OutboundAction::SendTypingIndicator { target } => {
                // Slack Web API bots do not expose a separate REST typing endpoint; no-op receipt.
                Ok(DeliveryReceipt::single(PlatformId::Slack, target.container_id, None, current_epoch_ms()))
            }
            OutboundAction::AcknowledgeCallback { target, ack } => {
                if let Some(url) = target.response_url.as_deref() {
                    return self.respond_via_response_url(url, &target, &ack).await;
                }
                Ok(DeliveryReceipt::single(PlatformId::Slack, target.container_id, None, current_epoch_ms()))
            }
        }
    }

    async fn health_check(&self) -> OmniResult<()> {
        let _ = self.call_slack_api("auth.test", None, &json!({})).await?;
        Ok(())
    }
}

#[async_trait]
impl WebhookEndpointHandler for SlackAdapter {
    fn platform(&self) -> PlatformId {
        PlatformId::Slack
    }

    async fn handle_request(&self, req: RawWebhookRequest, now_ms: i64) -> RawWebhookResponse {
        if let Err(err) = self.verifier.verify_request(&req, now_ms) {
            return RawWebhookResponse::json(
                401,
                &json!({ "ok": false, "error": err.to_string() }),
            );
        }

        match self.parser.parse_webhook(&req, now_ms) {
            Ok(SlackInboundOutcome::UrlVerificationChallenge { challenge }) => {
                RawWebhookResponse::json(200, &json!({ "challenge": challenge }))
            }
            Ok(SlackInboundOutcome::IgnoredBotOrSubtype { .. }) => RawWebhookResponse::empty(200),
            Ok(SlackInboundOutcome::Event(ev)) => {
                if let Some(tx) = &self.inbound_tx {
                    let _ = tx.try_send(*ev);
                }
                RawWebhookResponse::empty(200)
            }
            Err(err) => RawWebhookResponse::json(
                400,
                &json!({ "ok": false, "error": err.to_string() }),
            ),
        }
    }
}

pub(crate) fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1_000, |d| d.as_millis() as i64)
}
