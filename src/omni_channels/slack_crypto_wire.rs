use std::collections::BTreeMap;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

use super::card_ast::constant_time_eq;
use super::envelope::{
    AttachmentDescriptor, CardActionCallback, CommandInvocation, ConversationScope, InboundEvent,
    InboundPayload, MediaModality, MentionTarget, ModalSubmission, ReactionDelta, ScopeKind,
    SenderProfile,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::thread_context::ThreadContextIr;
use super::webhook_http::{RawWebhookRequest, decode_hex_bytes};

type HmacSha256 = Hmac<Sha256>;

/// Verifies Slack `X-Slack-Signature` (`v0=<hmac_sha256_hex>`) over `v0:{timestamp}:{raw_body}`
/// with replay-window enforcement (`max_skew_seconds`, default 300s).
#[derive(Debug, Clone)]
pub struct SlackSignatureVerifier {
    signing_secret: Vec<u8>,
    max_skew_seconds: i64,
}

impl SlackSignatureVerifier {
    pub fn new(signing_secret: impl AsRef<[u8]>, max_skew_seconds: i64) -> Self {
        Self {
            signing_secret: signing_secret.as_ref().to_vec(),
            max_skew_seconds: max_skew_seconds.max(30),
        }
    }

    pub fn compute_signature(&self, timestamp_sec: i64, raw_body: &[u8]) -> String {
        let mut mac =
            HmacSha256::new_from_slice(&self.signing_secret).expect("HMAC accepts any key length");
        mac.update(format!("v0:{timestamp_sec}:").as_bytes());
        mac.update(raw_body);
        let digest = mac.finalize().into_bytes();
        let mut out = String::with_capacity(3 + digest.len() * 2);
        out.push_str("v0=");
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    pub fn verify_request(&self, req: &RawWebhookRequest, now_ms: i64) -> OmniResult<()> {
        let ts_raw = req
            .header("x-slack-request-timestamp")
            .ok_or_else(|| OmniError::SignatureMismatch {
                platform: PlatformId::Slack,
                detail: "missing X-Slack-Request-Timestamp header".into(),
            })?;
        let ts_sec = ts_raw
            .trim()
            .parse::<i64>()
            .map_err(|_| OmniError::SignatureMismatch {
                platform: PlatformId::Slack,
                detail: "invalid integer X-Slack-Request-Timestamp".into(),
            })?;

        let now_sec = now_ms / 1_000;
        let skew = (now_sec - ts_sec).abs();
        if skew > self.max_skew_seconds {
            return Err(OmniError::ReplayRejected {
                platform: PlatformId::Slack,
                skew_seconds: skew,
                event_id: req.header("x-slack-retry-num").map(ToOwned::to_owned),
            });
        }

        let sig_header = req
            .header("x-slack-signature")
            .ok_or_else(|| OmniError::SignatureMismatch {
                platform: PlatformId::Slack,
                detail: "missing X-Slack-Signature header".into(),
            })?;
        let provided_hex = sig_header
            .trim()
            .strip_prefix("v0=")
            .ok_or_else(|| OmniError::SignatureMismatch {
                platform: PlatformId::Slack,
                detail: "X-Slack-Signature must start with 'v0='".into(),
            })?;
        let provided_bytes = decode_hex_bytes(provided_hex).ok_or_else(|| OmniError::SignatureMismatch {
            platform: PlatformId::Slack,
            detail: "X-Slack-Signature contains invalid hex characters".into(),
        })?;

        let mut mac =
            HmacSha256::new_from_slice(&self.signing_secret).expect("HMAC accepts any key length");
        mac.update(format!("v0:{ts_sec}:").as_bytes());
        mac.update(&req.body);
        let expected = mac.finalize().into_bytes();

        if !constant_time_eq(&provided_bytes, &expected) {
            return Err(OmniError::SignatureMismatch {
                platform: PlatformId::Slack,
                detail: "v0 HMAC-SHA256 digest mismatch".into(),
            });
        }
        Ok(())
    }
}

/// Discriminated result of parsing an authenticated Slack webhook payload.
#[derive(Debug, Clone, PartialEq)]
pub enum SlackInboundOutcome {
    UrlVerificationChallenge { challenge: String },
    IgnoredBotOrSubtype { reason: String },
    Event(Box<InboundEvent>),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SlackFileWire {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub mimetype: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub url_private_download: Option<String>,
    #[serde(default)]
    pub url_private: Option<String>,
    #[serde(default)]
    pub original_w: Option<u32>,
    #[serde(default)]
    pub original_h: Option<u32>,
}

/// Parse Slack Events API JSON, Slash Commands (`application/x-www-form-urlencoded`),
/// and Interactive Block Kit / View Submission payloads (`payload=<urlencoded_json>`).
pub struct SlackWireParser {
    pub bot_user_id: Option<String>,
}

impl SlackWireParser {
    pub fn new(bot_user_id: Option<String>) -> Self {
        Self { bot_user_id }
    }

    pub fn parse_webhook(&self, req: &RawWebhookRequest, now_ms: i64) -> OmniResult<SlackInboundOutcome> {
        let content_type = req.header("content-type").unwrap_or("").to_ascii_lowercase();
        if content_type.contains("application/x-www-form-urlencoded") {
            let form = req.parse_form_urlencoded(PlatformId::Slack)?;
            if let Some(payload_json) = form.get("payload") {
                return self.parse_interactive_payload(payload_json, now_ms);
            }
            if form.contains_key("command") {
                return self.parse_slash_command(&form, now_ms);
            }
            return Err(OmniError::MalformedWirePayload {
                platform: PlatformId::Slack,
                reason: "form-urlencoded Slack webhook missing 'payload' or 'command'".into(),
            });
        }

        let root: Value = serde_json::from_slice(&req.body).map_err(|e| OmniError::MalformedWirePayload {
            platform: PlatformId::Slack,
            reason: format!("invalid Slack Events JSON: {e}"),
        })?;
        self.parse_events_api(&root, now_ms)
    }

    pub fn parse_events_api(&self, root: &Value, fallback_now_ms: i64) -> OmniResult<SlackInboundOutcome> {
        let outer_type = root.get("type").and_then(Value::as_str).unwrap_or("");
        if outer_type == "url_verification" {
            let challenge = root
                .get("challenge")
                .and_then(Value::as_str)
                .ok_or_else(|| OmniError::MalformedWirePayload {
                    platform: PlatformId::Slack,
                    reason: "url_verification missing challenge string".into(),
                })?;
            return Ok(SlackInboundOutcome::UrlVerificationChallenge {
                challenge: challenge.to_string(),
            });
        }
        if outer_type != "event_callback" {
            return Err(OmniError::MalformedWirePayload {
                platform: PlatformId::Slack,
                reason: format!("unsupported Slack outer type '{outer_type}'"),
            });
        }

        let team_id = root.get("team_id").and_then(Value::as_str).map(ToOwned::to_owned);
        let event_id = root.get("event_id").and_then(Value::as_str).unwrap_or("").to_string();
        let ev = root.get("event").ok_or_else(|| OmniError::MalformedWirePayload {
            platform: PlatformId::Slack,
            reason: "event_callback missing inner 'event' object".into(),
        })?;

        // Ignore bot messages and message_changed / message_deleted noise loops.
        if ev.get("bot_id").is_some() {
            return Ok(SlackInboundOutcome::IgnoredBotOrSubtype { reason: "bot_id present".into() });
        }
        let subtype = ev.get("subtype").and_then(Value::as_str).unwrap_or("");
        if !subtype.is_empty() && subtype != "file_share" && subtype != "thread_broadcast" {
            return Ok(SlackInboundOutcome::IgnoredBotOrSubtype {
                reason: format!("ignored subtype '{subtype}'"),
            });
        }

        let user_id = ev.get("user").and_then(Value::as_str).unwrap_or("").to_string();
        if self.bot_user_id.as_deref().is_some_and(|b| b == user_id) {
            return Ok(SlackInboundOutcome::IgnoredBotOrSubtype { reason: "self bot user".into() });
        }

        let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
        match ev_type {
            "message" | "app_mention" => {
                let channel_id = ev.get("channel").and_then(Value::as_str).unwrap_or("").to_string();
                let ts_str = ev.get("ts").and_then(Value::as_str).unwrap_or("").to_string();
                let timestamp_ms = parse_slack_ts_ms(&ts_str).unwrap_or(fallback_now_ms);
                let thread_ts = ev.get("thread_ts").and_then(Value::as_str);

                let thread = match thread_ts {
                    Some(root_ts) => ThreadContextIr::slack_thread(root_ts, Some(ts_str.clone())),
                    None => ThreadContextIr::unthreaded(),
                };

                let raw_text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                let (clean_text, mentions, self_mentioned) =
                    extract_slack_mentions(raw_text, self.bot_user_id.as_deref());

                let channel_type = ev.get("channel_type").and_then(Value::as_str).unwrap_or("");
                let kind = classify_slack_channel(&channel_id, channel_type);
                let mut scope = ConversationScope::channel(PlatformId::Slack, kind, channel_id);
                scope.workspace_id.clone_from(&team_id);
                scope.bot_mentioned = kind == ScopeKind::DirectMessage || ev_type == "app_mention" || self_mentioned;

                let mut sender = SenderProfile::new(PlatformId::Slack, user_id);
                sender.tenant_or_workspace_id = team_id;

                let attachments = parse_slack_files(ev.get("files"));
                Ok(build_slack_event(
                    event_id,
                    (!ts_str.is_empty()).then_some(ts_str),
                    timestamp_ms,
                    sender,
                    scope,
                    thread,
                    InboundPayload::Message {
                        text: clean_text,
                        raw_markup_text: Some(raw_text.to_string()),
                        mentions,
                        attachments,
                    },
                ))
            }
            "reaction_added" | "reaction_removed" => {
                let item = ev.get("item");
                let channel_id = item.and_then(|i| i.get("channel")).and_then(Value::as_str).unwrap_or("").to_string();
                let target_ts = item.and_then(|i| i.get("ts")).and_then(Value::as_str).unwrap_or("").to_string();
                let emoji = ev.get("reaction").and_then(Value::as_str).unwrap_or("").to_string();
                let event_ts = ev
                    .get("event_ts")
                    .and_then(Value::as_str)
                    .and_then(parse_slack_ts_ms)
                    .unwrap_or(fallback_now_ms);

                let mut sender = SenderProfile::new(PlatformId::Slack, user_id);
                sender.tenant_or_workspace_id.clone_from(&team_id);
                let mut scope = ConversationScope::channel(
                    PlatformId::Slack,
                    classify_slack_channel(&channel_id, ""),
                    channel_id,
                );
                scope.workspace_id = team_id;

                Ok(build_slack_event(
                    event_id,
                    None,
                    event_ts,
                    sender,
                    scope,
                    ThreadContextIr::unthreaded(),
                    InboundPayload::Reaction(ReactionDelta {
                        target_message_id: target_ts,
                        emoji,
                        added: ev_type == "reaction_added",
                    }),
                ))
            }
            other => Ok(SlackInboundOutcome::IgnoredBotOrSubtype {
                reason: format!("unhandled event type '{other}'"),
            }),
        }
    }

    pub fn parse_slash_command(
        &self,
        form: &BTreeMap<String, String>,
        now_ms: i64,
    ) -> OmniResult<SlackInboundOutcome> {
        let command = form
            .get("command")
            .map(|c| c.trim_start_matches('/').to_string())
            .filter(|c| !c.is_empty())
            .ok_or_else(|| OmniError::MalformedWirePayload {
                platform: PlatformId::Slack,
                reason: "slash command form missing 'command'".into(),
            })?;
        let user_id = form.get("user_id").cloned().unwrap_or_default();
        let channel_id = form.get("channel_id").cloned().unwrap_or_default();
        let team_id = form.get("team_id").cloned();
        let trigger_id = form.get("trigger_id").cloned().unwrap_or_default();
        let response_url = form.get("response_url").cloned();
        let raw_args = form.get("text").cloned().unwrap_or_default();

        let mut sender = SenderProfile::new(PlatformId::Slack, user_id);
        sender.username = form.get("user_name").cloned();
        sender.tenant_or_workspace_id.clone_from(&team_id);

        let mut scope = ConversationScope::channel(
            PlatformId::Slack,
            classify_slack_channel(&channel_id, ""),
            channel_id,
        );
        scope.container_name = form.get("channel_name").cloned();
        scope.workspace_id = team_id;
        scope.bot_mentioned = true;

        Ok(build_slack_event(
            trigger_id.clone(),
            None,
            now_ms,
            sender,
            scope,
            ThreadContextIr::unthreaded(),
            InboundPayload::Command(CommandInvocation {
                command_name: command,
                raw_args,
                parsed_options: BTreeMap::new(),
                response_url,
                interaction_token: (!trigger_id.is_empty()).then_some(trigger_id),
            }),
        ))
    }

    pub fn parse_interactive_payload(
        &self,
        raw_json: &str,
        now_ms: i64,
    ) -> OmniResult<SlackInboundOutcome> {
        let root: Value = serde_json::from_str(raw_json).map_err(|e| OmniError::MalformedWirePayload {
            platform: PlatformId::Slack,
            reason: format!("invalid Slack interactive payload JSON: {e}"),
        })?;
        let ptype = root.get("type").and_then(Value::as_str).unwrap_or("");
        let user_obj = root.get("user");
        let user_id = user_obj.and_then(|u| u.get("id")).and_then(Value::as_str).unwrap_or("").to_string();
        let team_id = root.get("team").and_then(|t| t.get("id")).and_then(Value::as_str).map(ToOwned::to_owned);
        let trigger_id = root.get("trigger_id").and_then(Value::as_str).map(ToOwned::to_owned);
        let response_url = root.get("response_url").and_then(Value::as_str).map(ToOwned::to_owned);

        let mut sender = SenderProfile::new(PlatformId::Slack, user_id);
        sender.username = user_obj.and_then(|u| u.get("username")).and_then(Value::as_str).map(ToOwned::to_owned);
        sender.display_name = user_obj.and_then(|u| u.get("name")).and_then(Value::as_str).map(ToOwned::to_owned);
        sender.tenant_or_workspace_id.clone_from(&team_id);

        let channel_id = root
            .get("channel")
            .and_then(|c| c.get("id"))
            .or_else(|| root.get("container").and_then(|c| c.get("channel_id")))
            .and_then(Value::as_str)
            .unwrap_or("modal")
            .to_string();

        let msg_ts = root
            .get("message")
            .and_then(|m| m.get("ts"))
            .or_else(|| root.get("container").and_then(|c| c.get("message_ts")))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let thread = match root.get("message").and_then(|m| m.get("thread_ts")).and_then(Value::as_str) {
            Some(rts) => ThreadContextIr::slack_thread(rts, msg_ts.clone()),
            None => ThreadContextIr::unthreaded(),
        };

        let mut scope = ConversationScope::channel(
            PlatformId::Slack,
            classify_slack_channel(&channel_id, ""),
            channel_id,
        );
        scope.workspace_id = team_id;
        scope.bot_mentioned = true;

        match ptype {
            "block_actions" => {
                let first_action = root
                    .get("actions")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .ok_or_else(|| OmniError::MalformedWirePayload {
                        platform: PlatformId::Slack,
                        reason: "block_actions missing actions[0]".into(),
                    })?;
                let action_id = first_action.get("action_id").and_then(Value::as_str).unwrap_or("").to_string();
                let action_ts = first_action.get("action_ts").and_then(Value::as_str).unwrap_or("");
                let timestamp_ms = parse_slack_ts_ms(action_ts).unwrap_or(now_ms);
                let (card_id, state_payload) = decode_slack_button_value(first_action.get("value"));

                let mut selected_values = Vec::new();
                if let Some(opt) = first_action.get("selected_option").and_then(|o| o.get("value")).and_then(Value::as_str) {
                    selected_values.push(opt.to_string());
                }
                if let Some(opts) = first_action.get("selected_options").and_then(Value::as_array) {
                    for o in opts {
                        if let Some(v) = o.get("value").and_then(Value::as_str) {
                            selected_values.push(v.to_string());
                        }
                    }
                }
                let raw_ev_id = format!("ba:{}:{action_id}:{action_ts}", sender.platform_user_id);
                Ok(build_slack_event(
                    raw_ev_id,
                    msg_ts.clone(),
                    timestamp_ms,
                    sender,
                    scope,
                    thread,
                    InboundPayload::CardAction(CardActionCallback {
                        action_id,
                        card_id,
                        selected_values,
                        state_payload,
                        signed_token: None,
                        source_message_id: msg_ts,
                        interaction_token: trigger_id,
                        response_url,
                    }),
                ))
            }
            "view_submission" => {
                let view = root.get("view").ok_or_else(|| OmniError::MalformedWirePayload {
                    platform: PlatformId::Slack,
                    reason: "view_submission missing 'view'".into(),
                })?;
                let callback_id = view.get("callback_id").and_then(Value::as_str).unwrap_or("").to_string();
                let private_metadata = view.get("private_metadata").and_then(Value::as_str).map(ToOwned::to_owned);
                let view_id = view.get("id").and_then(Value::as_str).unwrap_or("view");
                let fields = extract_slack_view_state(view.get("state"));
                let raw_ev_id = format!("vs:{view_id}:{now_ms}");
                Ok(build_slack_event(
                    raw_ev_id,
                    msg_ts.clone(),
                    now_ms,
                    sender,
                    scope,
                    thread,
                    InboundPayload::ModalSubmit(ModalSubmission {
                        callback_id,
                        fields,
                        private_metadata,
                        source_message_id: msg_ts,
                        interaction_token: trigger_id,
                    }),
                ))
            }
            other => Ok(SlackInboundOutcome::IgnoredBotOrSubtype {
                reason: format!("unhandled interactive type '{other}'"),
            }),
        }
    }
}

fn build_slack_event(
    platform_event_id: String,
    platform_message_id: Option<String>,
    timestamp_ms: i64,
    sender: SenderProfile,
    scope: ConversationScope,
    thread: ThreadContextIr,
    payload: InboundPayload,
) -> SlackInboundOutcome {
    let event_uid = InboundEvent::compute_dedup_fingerprint(
        PlatformId::Slack,
        &platform_event_id,
        &sender.platform_user_id,
        timestamp_ms,
    );
    SlackInboundOutcome::Event(Box::new(InboundEvent {
        event_uid,
        platform: PlatformId::Slack,
        platform_event_id,
        platform_message_id,
        timestamp_ms,
        sender,
        scope,
        thread,
        payload,
        raw_attributes: BTreeMap::new(),
    }))
}

pub fn parse_slack_ts_ms(ts: &str) -> Option<i64> {
    let trimmed = ts.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (secs_str, frac_str) = trimmed.split_once('.').unwrap_or((trimmed, "0"));
    let secs = secs_str.parse::<i64>().ok()?;
    let mut padded = String::from(frac_str);
    while padded.len() < 3 {
        padded.push('0');
    }
    let millis = padded[..3].parse::<i64>().unwrap_or(0);
    Some(secs.saturating_mul(1_000).saturating_add(millis))
}

fn classify_slack_channel(channel_id: &str, channel_type: &str) -> ScopeKind {
    if channel_type == "im" || channel_id.starts_with('D') {
        ScopeKind::DirectMessage
    } else if channel_type == "group" || channel_type == "mpim" || channel_id.starts_with('G') {
        ScopeKind::PrivateChannel
    } else {
        ScopeKind::PublicChannel
    }
}

/// Extract `<@U12345|alice>` / `<@U12345>` mentions and strip leading bot mention prefix.
pub fn extract_slack_mentions(raw: &str, bot_user_id: Option<&str>) -> (String, Vec<MentionTarget>, bool) {
    let mut mentions = Vec::new();
    let mut self_mentioned = false;
    let mut rest = raw;

    while let Some(start) = rest.find("<@") {
        let after = &rest[start + 2..];
        if let Some(end) = after.find('>') {
            let token = &after[..end];
            let (uid, label) = match token.split_once('|') {
                Some((u, l)) => (u, Some(l.to_string())),
                None => (token, None),
            };
            let is_self = bot_user_id.is_some_and(|b| b == uid);
            if is_self {
                self_mentioned = true;
            }
            mentions.push(MentionTarget {
                user_id: uid.to_string(),
                display_text: label,
                is_self_bot: is_self,
                char_offset: None,
            });
            rest = &after[end + 1..];
        } else {
            break;
        }
    }

    let mut clean = raw.to_string();
    if let Some(bot_id) = bot_user_id {
        let prefix = format!("<@{bot_id}>");
        if let Some(stripped) = clean.trim_start().strip_prefix(&prefix) {
            clean = stripped.trim_start_matches([':', ',', ' ']).to_string();
        }
    }
    (clean, mentions, self_mentioned)
}

fn parse_slack_files(files_val: Option<&Value>) -> Vec<AttachmentDescriptor> {
    let Some(arr) = files_val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if let Ok(fw) = serde_json::from_value::<SlackFileWire>(item.clone()) {
            let mime = fw.mimetype.unwrap_or_else(|| "application/octet-stream".into());
            out.push(AttachmentDescriptor {
                attachment_id: fw.id.clone(),
                filename: fw.name.unwrap_or_else(|| fw.id.clone()),
                modality: MediaModality::from_mime(&mime),
                mime_type: mime,
                size_bytes: fw.size,
                source_url: fw.url_private_download.or(fw.url_private),
                platform_file_key: Some(fw.id),
                sha256_hex: None,
                width: fw.original_w,
                height: fw.original_h,
                duration_ms: None,
                requires_authenticated_fetch: true,
            });
        }
    }
    out
}

fn decode_slack_button_value(val: Option<&Value>) -> (Option<String>, BTreeMap<String, String>) {
    let Some(raw) = val.and_then(Value::as_str) else {
        return (None, BTreeMap::new());
    };
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        let card_id = parsed.get("card_id").and_then(Value::as_str).map(ToOwned::to_owned);
        let mut params = BTreeMap::new();
        if let Some(obj) = parsed.get("params").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    params.insert(k.clone(), s.to_string());
                }
            }
        }
        return (card_id, params);
    }
    (None, BTreeMap::from([("raw_value".into(), raw.to_string())]))
}

fn extract_slack_view_state(state_val: Option<&Value>) -> BTreeMap<String, Value> {
    let mut fields = BTreeMap::new();
    let Some(blocks) = state_val.and_then(|s| s.get("values")).and_then(Value::as_object) else {
        return fields;
    };
    for (_block_id, actions_val) in blocks {
        if let Some(actions) = actions_val.as_object() {
            for (action_id, entry) in actions {
                if let Some(v) = entry.get("value") {
                    fields.insert(action_id.clone(), v.clone());
                } else if let Some(opt) = entry.get("selected_option").and_then(|o| o.get("value")) {
                    fields.insert(action_id.clone(), opt.clone());
                }
            }
        }
    }
    fields
}
