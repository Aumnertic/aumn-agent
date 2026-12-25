use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::envelope::{
    AttachmentDescriptor, ConversationScope, InboundEvent, InboundPayload, MediaModality,
    MentionTarget, ReactionDelta, ScopeKind, SenderProfile,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::thread_context::ThreadContextIr;
use super::webhook_http::percent_encode_component;

/// Top-level Matrix `/_matrix/client/v3/sync` response envelope.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MatrixSyncResponse {
    pub next_batch: String,
    #[serde(default)]
    pub rooms: MatrixRoomsSync,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MatrixRoomsSync {
    #[serde(default)]
    pub join: BTreeMap<String, MatrixJoinedRoom>,
    #[serde(default)]
    pub invite: BTreeMap<String, MatrixInvitedRoom>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MatrixJoinedRoom {
    #[serde(default)]
    pub timeline: MatrixTimeline,
    #[serde(default)]
    pub state: MatrixStateBatch,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MatrixTimeline {
    #[serde(default)]
    pub events: Vec<MatrixRoomEvent>,
    #[serde(default)]
    pub prev_batch: Option<String>,
    #[serde(default)]
    pub limited: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MatrixStateBatch {
    #[serde(default)]
    pub events: Vec<MatrixRoomEvent>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MatrixInvitedRoom {
    #[serde(default)]
    pub invite_state: MatrixStateBatch,
}

/// Matrix ClientEvent inside a room timeline or state block.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MatrixRoomEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub sender: Option<String>,
    #[serde(default)]
    pub origin_server_ts: Option<i64>,
    #[serde(default)]
    pub state_key: Option<String>,
    #[serde(default)]
    pub content: Value,
    #[serde(default)]
    pub unsigned: Value,
}

/// Convert a Matrix `mxc://<server_name>/<media_id>` URI into an authenticated Matrix v1.11 download URL.
pub fn resolve_mxc_download_url(homeserver_base: &str, mxc_uri: &str) -> Option<String> {
    let rest = mxc_uri.trim().strip_prefix("mxc://")?;
    let (server, media_id) = rest.split_once('/')?;
    if server.is_empty() || media_id.is_empty() {
        return None;
    }
    Some(format!(
        "{}/_matrix/client/v1/media/download/{}/{}",
        homeserver_base.trim_end_matches('/'),
        percent_encode_component(server),
        percent_encode_component(media_id)
    ))
}

/// Strip Matrix reply fallback quotes (`> <@alice:example.org> ...` and `<mx-reply>...</mx-reply>`).
pub fn strip_matrix_reply_fallback(body: &str) -> String {
    let mut lines = body.lines().peekable();
    let mut stripped_quote = false;
    while let Some(line) = lines.peek() {
        if line.starts_with("> ") || *line == ">" {
            stripped_quote = true;
            lines.next();
        } else {
            break;
        }
    }
    if stripped_quote && lines.peek().is_some_and(|l| l.trim().is_empty()) {
        lines.next();
    }
    let out: Vec<&str> = lines.collect();
    if out.is_empty() {
        body.trim().to_string()
    } else {
        out.join("\n")
    }
}

pub fn strip_mx_reply_html(formatted_body: &str) -> String {
    if let Some(start) = formatted_body.find("<mx-reply>")
        && let Some(end_rel) = formatted_body[start..].find("</mx-reply>")
    {
        let mut out = String::with_capacity(formatted_body.len());
        out.push_str(&formatted_body[..start]);
        out.push_str(&formatted_body[start + end_rel + "</mx-reply>".len()..]);
        return out.trim().to_string();
    }
    formatted_body.to_string()
}

/// Normalizer converting Matrix room timeline events into `InboundEvent`s.
pub struct MatrixWireParser {
    pub self_user_id: String,
    pub homeserver_url: String,
}

impl MatrixWireParser {
    pub fn new(self_user_id: impl Into<String>, homeserver_url: impl Into<String>) -> Self {
        Self {
            self_user_id: self_user_id.into(),
            homeserver_url: homeserver_url.into(),
        }
    }

    pub fn homeserver_domain(&self) -> Option<&str> {
        self.self_user_id.split_once(':').map(|(_, dom)| dom)
    }

    /// Normalize a decrypted or plaintext Matrix timeline event into an `InboundEvent` if actionable.
    pub fn parse_room_event(
        &self,
        room_id: &str,
        is_direct_room: bool,
        ev: &MatrixRoomEvent,
        fallback_now_ms: i64,
    ) -> OmniResult<Option<InboundEvent>> {
        let sender_mxid = ev.sender.as_deref().unwrap_or("");
        if sender_mxid.is_empty() || sender_mxid == self.self_user_id {
            return Ok(None);
        }

        // Ignore redacted tombstone events (`unsigned.redacted_because`).
        if ev.unsigned.get("redacted_because").is_some() {
            return Ok(None);
        }

        let event_id = ev.event_id.clone().unwrap_or_default();
        let timestamp_ms = ev.origin_server_ts.filter(|&t| t > 0).unwrap_or(fallback_now_ms);
        let mut sender = SenderProfile::new(PlatformId::Matrix, sender_mxid);
        sender.tenant_or_workspace_id = sender_mxid.split_once(':').map(|(_, hs)| hs.to_string());

        match ev.event_type.as_str() {
            "m.room.message" => {
                // Support `m.replace` message edits seamlessly via `m.new_content`.
                let effective_content = ev
                    .content
                    .get("m.new_content")
                    .filter(|v| v.is_object())
                    .unwrap_or(&ev.content);

                let msgtype = effective_content
                    .get("msgtype")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if msgtype.is_empty() {
                    return Ok(None);
                }

                let raw_body = effective_content
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let thread = extract_matrix_thread_ir(&ev.content);
                let clean_body = if thread.is_threaded() {
                    strip_matrix_reply_fallback(raw_body)
                } else {
                    raw_body.to_string()
                };

                let raw_html = effective_content
                    .get("formatted_body")
                    .and_then(Value::as_str)
                    .map(strip_mx_reply_html);

                let (mentions, self_mentioned) =
                    extract_matrix_mentions(effective_content, &clean_body, &self.self_user_id);

                let attachments = extract_matrix_media_attachment(
                    &event_id,
                    msgtype,
                    effective_content,
                    &self.homeserver_url,
                );

                let kind = if is_direct_room {
                    ScopeKind::DirectMessage
                } else {
                    ScopeKind::GroupChat
                };
                let mut scope = ConversationScope::channel(PlatformId::Matrix, kind, room_id);
                scope.workspace_id = self.homeserver_domain().map(ToOwned::to_owned);
                scope.bot_mentioned = is_direct_room || self_mentioned;

                let event_uid = InboundEvent::compute_dedup_fingerprint(
                    PlatformId::Matrix,
                    &event_id,
                    &sender.platform_user_id,
                    timestamp_ms,
                );

                Ok(Some(InboundEvent {
                    event_uid,
                    platform: PlatformId::Matrix,
                    platform_event_id: event_id.clone(),
                    platform_message_id: (!event_id.is_empty()).then_some(event_id),
                    timestamp_ms,
                    sender,
                    scope,
                    thread,
                    payload: InboundPayload::Message {
                        text: clean_body,
                        raw_markup_text: raw_html,
                        mentions,
                        attachments,
                    },
                    raw_attributes: BTreeMap::new(),
                }))
            }
            "m.reaction" => {
                let relates = ev.content.get("m.relates_to");
                let rel_type = relates.and_then(|r| r.get("rel_type")).and_then(Value::as_str);
                if rel_type != Some("m.annotation") {
                    return Ok(None);
                }
                let target_id = relates
                    .and_then(|r| r.get("event_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let key = relates
                    .and_then(|r| r.get("key"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if target_id.is_empty() || key.is_empty() {
                    return Ok(None);
                }
                let scope = ConversationScope::channel(
                    PlatformId::Matrix,
                    if is_direct_room { ScopeKind::DirectMessage } else { ScopeKind::GroupChat },
                    room_id,
                );
                let event_uid = InboundEvent::compute_dedup_fingerprint(
                    PlatformId::Matrix,
                    &event_id,
                    &sender.platform_user_id,
                    timestamp_ms,
                );
                Ok(Some(InboundEvent {
                    event_uid,
                    platform: PlatformId::Matrix,
                    platform_event_id: event_id,
                    platform_message_id: None,
                    timestamp_ms,
                    sender,
                    scope,
                    thread: ThreadContextIr::unthreaded(),
                    payload: InboundPayload::Reaction(ReactionDelta {
                        target_message_id: target_id,
                        emoji: key,
                        added: true,
                    }),
                    raw_attributes: BTreeMap::new(),
                }))
            }
            _ => Err(OmniError::UnsupportedCapability {
                platform: PlatformId::Matrix,
                capability: ev.event_type.clone(),
                detail: "event type is not an actionable message or reaction".into(),
            })
            .or(Ok(None)),
        }
    }

    /// Build a Matrix `m.room.message` JSON body with optional HTML and thread/reply relations.
    pub fn build_outbound_message_content(
        plain_body: &str,
        html_body: Option<&str>,
        thread: &ThreadContextIr,
    ) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("msgtype".into(), json!("m.text"));
        obj.insert("body".into(), json!(plain_body));
        if let Some(html) = html_body {
            obj.insert("format".into(), json!("org.matrix.custom.html"));
            obj.insert("formatted_body".into(), json!(html));
        }
        if let Value::Object(rel_fields) = thread.encode_platform_wire_fields(PlatformId::Matrix) {
            for (k, v) in rel_fields {
                obj.insert(k, v);
            }
        }
        Value::Object(obj)
    }

    /// Build a Matrix `m.replace` in-place message edit event content.
    pub fn build_edit_message_content(target_event_id: &str, new_plain_text: &str) -> Value {
        json!({
            "msgtype": "m.text",
            "body": format!("* {new_plain_text}"),
            "m.new_content": {
                "msgtype": "m.text",
                "body": new_plain_text,
            },
            "m.relates_to": {
                "rel_type": "m.replace",
                "event_id": target_event_id,
            }
        })
    }
}

fn extract_matrix_thread_ir(content: &Value) -> ThreadContextIr {
    let Some(rel) = content.get("m.relates_to") else {
        return ThreadContextIr::unthreaded();
    };
    let rel_type = rel.get("rel_type").and_then(Value::as_str).unwrap_or("");
    if rel_type == "m.thread"
        && let Some(root_id) = rel.get("event_id").and_then(Value::as_str)
    {
        let reply_id = rel
            .get("m.in_reply_to")
            .and_then(|r| r.get("event_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        return ThreadContextIr::matrix_thread(root_id, reply_id);
    }
    if let Some(reply_id) = rel
        .get("m.in_reply_to")
        .and_then(|r| r.get("event_id"))
        .and_then(Value::as_str)
    {
        return ThreadContextIr::flat_quote(reply_id);
    }
    ThreadContextIr::unthreaded()
}

fn extract_matrix_mentions(
    content: &Value,
    clean_body: &str,
    self_user_id: &str,
) -> (Vec<MentionTarget>, bool) {
    let mut targets = Vec::new();
    let mut self_mentioned = false;

    if let Some(uids) = content
        .get("m.mentions")
        .and_then(|m| m.get("user_ids"))
        .and_then(Value::as_array)
    {
        for u in uids {
            if let Some(mxid) = u.as_str() {
                let is_self = mxid == self_user_id;
                if is_self {
                    self_mentioned = true;
                }
                targets.push(MentionTarget {
                    user_id: mxid.to_string(),
                    display_text: None,
                    is_self_bot: is_self,
                    char_offset: None,
                });
            }
        }
    }

    let localpart = self_user_id
        .strip_prefix('@')
        .and_then(|s| s.split_once(':').map(|(lp, _)| lp))
        .unwrap_or(self_user_id);
    if !self_mentioned && (clean_body.contains(self_user_id) || (!localpart.is_empty() && clean_body.contains(localpart))) {
        self_mentioned = true;
    }
    (targets, self_mentioned)
}

fn extract_matrix_media_attachment(
    event_id: &str,
    msgtype: &str,
    content: &Value,
    homeserver_url: &str,
) -> Vec<AttachmentDescriptor> {
    if !matches!(msgtype, "m.image" | "m.file" | "m.audio" | "m.video") {
        return Vec::new();
    }
    let Some(mxc_url) = content.get("url").and_then(Value::as_str) else {
        return Vec::new();
    };
    let info = content.get("info");
    let mime = info
        .and_then(|i| i.get("mimetype"))
        .and_then(Value::as_str)
        .unwrap_or(match msgtype {
            "m.image" => "image/png",
            "m.audio" => "audio/ogg",
            "m.video" => "video/mp4",
            _ => "application/octet-stream",
        })
        .to_string();
    let filename = content
        .get("filename")
        .or_else(|| content.get("body"))
        .and_then(Value::as_str)
        .unwrap_or("attachment")
        .to_string();

    vec![AttachmentDescriptor {
        attachment_id: format!("mx:{event_id}"),
        filename,
        modality: MediaModality::from_mime(&mime),
        mime_type: mime,
        size_bytes: info.and_then(|i| i.get("size")).and_then(Value::as_u64),
        source_url: resolve_mxc_download_url(homeserver_url, mxc_url),
        platform_file_key: Some(mxc_url.to_string()),
        sha256_hex: None,
        width: info.and_then(|i| i.get("w")).and_then(Value::as_u64).map(|v| v as u32),
        height: info.and_then(|i| i.get("h")).and_then(Value::as_u64).map(|v| v as u32),
        duration_ms: info.and_then(|i| i.get("duration")).and_then(Value::as_u64),
        requires_authenticated_fetch: true,
    }]
}
