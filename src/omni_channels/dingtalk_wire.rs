use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

use super::card_ast::constant_time_eq;
use super::envelope::{
    AttachmentDescriptor, CardActionCallback, ConversationScope, InboundEvent, InboundPayload,
    MediaModality, MentionTarget, ScopeKind, SenderProfile,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::thread_context::ThreadContextIr;
use super::webhook_http::{RawWebhookRequest, percent_encode_component};

type HmacSha256 = Hmac<Sha256>;

/// Cryptographic signer and verifier for DingTalk Enterprise Robot HTTP webhooks
/// and Custom Group Robot signed query URLs.
///
/// DingTalk signature formula:
/// `Base64(HmacSHA256(key = app_secret, msg = "{timestamp_ms}\n{app_secret}"))`
#[derive(Debug, Clone)]
pub struct DingTalkSignatureCodec {
    app_secret: String,
    max_skew_ms: i64,
}

impl DingTalkSignatureCodec {
    pub fn new(app_secret: impl Into<String>, max_skew_seconds: i64) -> Self {
        Self {
            app_secret: app_secret.into(),
            max_skew_ms: max_skew_seconds.max(60) * 1_000,
        }
    }

    pub fn compute_sign(&self, timestamp_ms: i64) -> String {
        let string_to_sign = format!("{timestamp_ms}\n{}", self.app_secret);
        let mut mac = HmacSha256::new_from_slice(self.app_secret.as_bytes())
            .expect("HMAC accepts arbitrary key lengths");
        mac.update(string_to_sign.as_bytes());
        STANDARD.encode(mac.finalize().into_bytes())
    }

    /// Verify incoming DingTalk Outgoing Robot HTTP headers (`timestamp` in ms + `sign`).
    pub fn verify_inbound_request(&self, req: &RawWebhookRequest, now_ms: i64) -> OmniResult<()> {
        let ts_raw = req
            .header("timestamp")
            .or_else(|| req.query_params.get("timestamp").map(String::as_str))
            .ok_or_else(|| OmniError::SignatureMismatch {
                platform: PlatformId::DingTalk,
                detail: "missing DingTalk 'timestamp' header/query".into(),
            })?;
        let ts_ms = ts_raw.trim().parse::<i64>().map_err(|_| OmniError::SignatureMismatch {
            platform: PlatformId::DingTalk,
            detail: "invalid integer DingTalk timestamp".into(),
        })?;

        let skew_ms = (now_ms - ts_ms).abs();
        if skew_ms > self.max_skew_ms {
            return Err(OmniError::ReplayRejected {
                platform: PlatformId::DingTalk,
                skew_seconds: skew_ms / 1_000,
                event_id: None,
            });
        }

        let provided_sign = req
            .header("sign")
            .or_else(|| req.query_params.get("sign").map(String::as_str))
            .ok_or_else(|| OmniError::SignatureMismatch {
                platform: PlatformId::DingTalk,
                detail: "missing DingTalk 'sign' header/query".into(),
            })?;
        let expected_sign = self.compute_sign(ts_ms);

        if !constant_time_eq(provided_sign.trim().as_bytes(), expected_sign.as_bytes()) {
            return Err(OmniError::SignatureMismatch {
                platform: PlatformId::DingTalk,
                detail: "DingTalk HMAC-SHA256 Base64 signature mismatch".into(),
            });
        }
        Ok(())
    }

    /// Build a signed Custom Robot Webhook URL (`...&timestamp={ms}&sign={urlencoded_sign}`).
    pub fn sign_custom_webhook_url(&self, base_webhook_url: &str, now_ms: i64) -> String {
        let sign = self.compute_sign(now_ms);
        let sep = if base_webhook_url.contains('?') { '&' } else { '?' };
        format!(
            "{base_webhook_url}{sep}timestamp={now_ms}&sign={}",
            percent_encode_component(&sign)
        )
    }
}

/// DingTalk Stream Mode WebSocket frame envelope (`/v1.0/gateway/connections/open`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DingTalkStreamFrame {
    pub spec_version: String,
    #[serde(rename = "type")]
    pub frame_type: String,
    pub headers: BTreeMap<String, String>,
    pub data: String,
}

impl DingTalkStreamFrame {
    pub fn topic(&self) -> Option<&str> {
        self.headers.get("topic").map(String::as_str)
    }

    pub fn message_id(&self) -> Option<&str> {
        self.headers.get("messageId").map(String::as_str)
    }

    /// Construct the required Stream Mode ACK / PONG response frame matching `messageId`.
    pub fn build_ack_frame(&self, response_json: &Value) -> Self {
        let mut ack_headers = BTreeMap::new();
        if let Some(mid) = self.message_id() {
            ack_headers.insert("messageId".into(), mid.to_string());
        }
        ack_headers.insert("contentType".into(), "application/json".into());
        Self {
            spec_version: self.spec_version.clone(),
            frame_type: "RESPONSE".into(),
            headers: ack_headers,
            data: serde_json::to_string(&json!({
                "code": 200,
                "headers": { "contentType": "application/json" },
                "message": "OK",
                "data": response_json.to_string(),
            }))
            .unwrap_or_else(|_| "{}".into()),
        }
    }
}

/// Outcome of parsing an inbound DingTalk Stream frame or HTTP Robot webhook.
#[derive(Debug, Clone, PartialEq)]
pub enum DingTalkInboundOutcome {
    SystemPing { pong_data: Value },
    Ignored { reason: String },
    Event(Box<InboundEvent>),
}

/// Wire parser for DingTalk Stream frames (`/v1.0/im/bot/messages/get`, `/v1.0/card/instances/callback`)
/// and HTTP Outgoing Robot JSON payloads.
pub struct DingTalkWireParser {
    pub robot_code: Option<String>,
}

impl DingTalkWireParser {
    pub fn new(robot_code: Option<String>) -> Self {
        Self { robot_code }
    }

    pub fn parse_stream_frame(
        &self,
        frame: &DingTalkStreamFrame,
        fallback_now_ms: i64,
    ) -> OmniResult<DingTalkInboundOutcome> {
        match frame.frame_type.as_str() {
            "SYSTEM" => {
                if frame.topic() == Some("ping") {
                    let parsed: Value = serde_json::from_str(&frame.data).unwrap_or_else(|_| json!({}));
                    return Ok(DingTalkInboundOutcome::SystemPing { pong_data: parsed });
                }
                Ok(DingTalkInboundOutcome::Ignored {
                    reason: format!("system topic {:?}", frame.topic()),
                })
            }
            "CALLBACK" | "EVENT" => {
                let inner: Value = serde_json::from_str(&frame.data).map_err(|e| {
                    OmniError::MalformedWirePayload {
                        platform: PlatformId::DingTalk,
                        reason: format!("invalid DingTalk stream frame data JSON: {e}"),
                    }
                })?;
                match frame.topic() {
                    Some("/v1.0/card/instances/callback") => {
                        self.parse_card_callback_json(&inner, frame.message_id(), fallback_now_ms)
                    }
                    _ => self.parse_robot_message_json(&inner, fallback_now_ms),
                }
            }
            other => Ok(DingTalkInboundOutcome::Ignored {
                reason: format!("unknown stream frame type '{other}'"),
            }),
        }
    }

    pub fn parse_robot_message_json(
        &self,
        root: &Value,
        fallback_now_ms: i64,
    ) -> OmniResult<DingTalkInboundOutcome> {
        let msg_id = root
            .get("msgId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let create_at = root
            .get("createAt")
            .and_then(Value::as_i64)
            .filter(|&t| t > 0)
            .unwrap_or(fallback_now_ms);
        let sender_id = root
            .get("senderStaffId")
            .or_else(|| root.get("senderId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if sender_id.is_empty() {
            return Err(OmniError::MalformedWirePayload {
                platform: PlatformId::DingTalk,
                reason: "DingTalk robot message missing senderStaffId/senderId".into(),
            });
        }

        let conv_id = root
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or(&sender_id)
            .to_string();
        let conv_type = root
            .get("conversationType")
            .and_then(Value::as_str)
            .unwrap_or("1");
        let is_dm = conv_type == "1";

        let mut sender = SenderProfile::new(PlatformId::DingTalk, sender_id);
        sender.display_name = root.get("senderNick").and_then(Value::as_str).map(ToOwned::to_owned);
        sender.tenant_or_workspace_id = root
            .get("senderCorpId")
            .or_else(|| root.get("chatbotCorpId"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        sender.is_admin = root.get("isAdmin").and_then(Value::as_bool).unwrap_or(false);

        let is_in_at_list = root.get("isInAtList").and_then(Value::as_bool).unwrap_or(false);
        let mut mentions = Vec::new();
        if let Some(arr) = root.get("atUsers").and_then(Value::as_array) {
            for u in arr {
                if let Some(uid) = u.get("dingtalkId").or_else(|| u.get("staffId")).and_then(Value::as_str) {
                    mentions.push(MentionTarget {
                        user_id: uid.to_string(),
                        display_text: None,
                        is_self_bot: is_in_at_list,
                        char_offset: None,
                    });
                }
            }
        }

        let mut scope = ConversationScope::channel(
            PlatformId::DingTalk,
            if is_dm { ScopeKind::DirectMessage } else { ScopeKind::GroupChat },
            conv_id,
        );
        scope.container_name = root
            .get("conversationTitle")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        scope.workspace_id.clone_from(&sender.tenant_or_workspace_id);
        scope.bot_mentioned = is_dm || is_in_at_list;

        let msgtype = root.get("msgtype").and_then(Value::as_str).unwrap_or("text");
        let (text, attachments) = extract_dingtalk_content(&msg_id, msgtype, root);

        let mut raw_attributes = BTreeMap::new();
        if let Some(session_wh) = root.get("sessionWebhook").and_then(Value::as_str) {
            raw_attributes.insert("session_webhook".into(), json!(session_wh));
        }

        let event_uid = InboundEvent::compute_dedup_fingerprint(
            PlatformId::DingTalk,
            &msg_id,
            &sender.platform_user_id,
            create_at,
        );

        Ok(DingTalkInboundOutcome::Event(Box::new(InboundEvent {
            event_uid,
            platform: PlatformId::DingTalk,
            platform_event_id: msg_id.clone(),
            platform_message_id: (!msg_id.is_empty()).then_some(msg_id),
            timestamp_ms: create_at,
            sender,
            scope,
            thread: ThreadContextIr::unthreaded(),
            payload: InboundPayload::Message {
                text,
                raw_markup_text: None,
                mentions,
                attachments,
            },
            raw_attributes,
        })))
    }

    pub fn parse_card_callback_json(
        &self,
        root: &Value,
        stream_msg_id: Option<&str>,
        fallback_now_ms: i64,
    ) -> OmniResult<DingTalkInboundOutcome> {
        let user_id = root
            .get("userId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let out_track_id = root
            .get("outTrackId")
            .and_then(Value::as_str)
            .unwrap_or("card")
            .to_string();
        let space_id = root
            .get("openSpaceId")
            .or_else(|| root.get("conversationId"))
            .and_then(Value::as_str)
            .unwrap_or(&user_id)
            .to_string();

        // DingTalk interactive card `content` is a JSON string holding `cardPrivateData.params`.
        let content_val: Value = match root.get("content") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
            Some(other) => other.clone(),
            None => json!({}),
        };
        let priv_data = content_val
            .get("cardPrivateData")
            .unwrap_or(&content_val);
        let action_id = priv_data
            .get("actionIds")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .or_else(|| priv_data.get("action_id").and_then(Value::as_str))
            .unwrap_or("card_click")
            .to_string();

        let mut params = BTreeMap::new();
        if let Some(p_obj) = priv_data.get("params").and_then(Value::as_object) {
            for (k, v) in p_obj {
                if let Some(s) = v.as_str() {
                    params.insert(k.clone(), s.to_string());
                }
            }
        }

        let mut sender = SenderProfile::new(PlatformId::DingTalk, user_id);
        sender.tenant_or_workspace_id = root.get("corpId").and_then(Value::as_str).map(ToOwned::to_owned);
        let mut scope = ConversationScope::channel(PlatformId::DingTalk, ScopeKind::GroupChat, space_id);
        scope.bot_mentioned = true;

        let ev_id = stream_msg_id
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("dt_cb:{out_track_id}:{action_id}:{fallback_now_ms}"));
        let event_uid = InboundEvent::compute_dedup_fingerprint(
            PlatformId::DingTalk,
            &ev_id,
            &sender.platform_user_id,
            fallback_now_ms,
        );

        Ok(DingTalkInboundOutcome::Event(Box::new(InboundEvent {
            event_uid,
            platform: PlatformId::DingTalk,
            platform_event_id: ev_id,
            platform_message_id: Some(out_track_id.clone()),
            timestamp_ms: fallback_now_ms,
            sender,
            scope,
            thread: ThreadContextIr::unthreaded(),
            payload: InboundPayload::CardAction(CardActionCallback {
                action_id,
                card_id: Some(out_track_id.clone()),
                selected_values: Vec::new(),
                state_payload: params,
                signed_token: None,
                source_message_id: Some(out_track_id),
                interaction_token: None,
                response_url: None,
            }),
            raw_attributes: BTreeMap::new(),
        })))
    }
}

fn extract_dingtalk_content(
    msg_id: &str,
    msgtype: &str,
    root: &Value,
) -> (String, Vec<AttachmentDescriptor>) {
    match msgtype {
        "text" => {
            let txt = root
                .get("text")
                .and_then(|t| t.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            (txt, Vec::new())
        }
        "richText" => {
            let mut text_parts = Vec::new();
            let mut atts = Vec::new();
            if let Some(items) = root
                .get("content")
                .and_then(|c| c.get("richText"))
                .and_then(Value::as_array)
            {
                for item in items {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        text_parts.push(t.to_string());
                    } else if let Some(dl_code) = item.get("downloadCode").and_then(Value::as_str) {
                        atts.push(AttachmentDescriptor {
                            attachment_id: format!("dt_rt:{msg_id}:{}", atts.len()),
                            filename: "richtext_image.png".into(),
                            mime_type: "image/png".into(),
                            modality: MediaModality::Image,
                            size_bytes: None,
                            source_url: None,
                            platform_file_key: Some(dl_code.to_string()),
                            sha256_hex: None,
                            width: None,
                            height: None,
                            duration_ms: None,
                            requires_authenticated_fetch: true,
                        });
                    }
                }
            }
            (text_parts.join(""), atts)
        }
        "picture" | "audio" | "file" => {
            let content = root.get("content").unwrap_or(&Value::Null);
            let dl_code = content
                .get("downloadCode")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let fname = content
                .get("fileName")
                .and_then(Value::as_str)
                .unwrap_or(msgtype)
                .to_string();
            let mime = match msgtype {
                "picture" => "image/jpeg",
                "audio" => "audio/amr",
                _ => "application/octet-stream",
            };
            let transcript = content
                .get("recognition")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (
                transcript,
                vec![AttachmentDescriptor {
                    attachment_id: format!("dt_media:{msg_id}"),
                    filename: fname,
                    mime_type: mime.into(),
                    modality: MediaModality::from_mime(mime),
                    size_bytes: None,
                    source_url: None,
                    platform_file_key: Some(dl_code),
                    sha256_hex: None,
                    width: None,
                    height: None,
                    duration_ms: content.get("duration").and_then(Value::as_u64),
                    requires_authenticated_fetch: true,
                }],
            )
        }
        _ => (String::new(), Vec::new()),
    }
}
