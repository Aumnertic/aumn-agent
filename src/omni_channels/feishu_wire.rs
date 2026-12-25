use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::card_feishu::FeishuCardCompiler;
use super::envelope::{
    AttachmentDescriptor, CallbackAck, CardActionCallback, ConversationScope, InboundEvent,
    InboundPayload, MediaModality, MentionTarget, ModalSubmission, ReactionDelta, ScopeKind,
    SenderProfile,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::thread_context::ThreadContextIr;

/// Discriminated outcome of parsing an inbound Feishu Event v2.0 or Interactive Card callback.
#[derive(Debug, Clone, PartialEq)]
pub enum FeishuInboundOutcome {
    UrlVerification { challenge: String },
    DuplicateOrIgnored { reason: String },
    Event {
        event: Box<InboundEvent>,
        sync_response_json: Option<Value>,
    },
}

/// Parser and response formatter for Feishu Event Subscription Schema 2.0 and Card Action Callbacks.
pub struct FeishuWireParser {
    pub bot_open_id: Option<String>,
}

impl FeishuWireParser {
    pub fn new(bot_open_id: Option<String>) -> Self {
        Self { bot_open_id }
    }

    pub fn parse_payload(&self, root: &Value, fallback_now_ms: i64) -> OmniResult<FeishuInboundOutcome> {
        if root.get("encrypt").is_some() && root.get("header").is_none() && root.get("type").is_none() {
            return Err(OmniError::UnsupportedCapability {
                platform: PlatformId::Feishu,
                capability: "aes_cbc_body_encryption".into(),
                detail: "configure plaintext HTTPS webhook with X-Lark-Signature verification".into(),
            });
        }

        if root.get("type").and_then(Value::as_str) == Some("url_verification") {
            let challenge = root
                .get("challenge")
                .and_then(Value::as_str)
                .ok_or_else(|| OmniError::MalformedWirePayload {
                    platform: PlatformId::Feishu,
                    reason: "Feishu url_verification missing challenge".into(),
                })?;
            return Ok(FeishuInboundOutcome::UrlVerification {
                challenge: challenge.to_string(),
            });
        }

        // Legacy v1 Interactive Card callback (top-level `action` + `open_id` + `open_message_id`)
        if root.get("action").is_some() && root.get("header").is_none() {
            return self.parse_card_callback_v1(root, fallback_now_ms);
        }

        let header = root.get("header").ok_or_else(|| OmniError::MalformedWirePayload {
            platform: PlatformId::Feishu,
            reason: "Feishu v2 payload missing 'header'".into(),
        })?;
        let event_type = header.get("event_type").and_then(Value::as_str).unwrap_or("");
        let event_id = header.get("event_id").and_then(Value::as_str).unwrap_or("").to_string();
        let tenant_key = header.get("tenant_key").and_then(Value::as_str).map(ToOwned::to_owned);
        let create_time_ms = header
            .get("create_time")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&t| t > 0)
            .unwrap_or(fallback_now_ms);

        let ev = root.get("event").unwrap_or(&Value::Null);

        match event_type {
            "im.message.receive_v1" => self.parse_message_receive(
                &event_id,
                tenant_key,
                create_time_ms,
                ev,
            ),
            "card.action.trigger" => self.parse_card_callback_v2(
                &event_id,
                tenant_key,
                create_time_ms,
                ev,
            ),
            "im.message.reaction.created_v1" | "im.message.reaction.deleted_v1" => {
                self.parse_reaction_event(
                    &event_id,
                    tenant_key,
                    create_time_ms,
                    event_type == "im.message.reaction.created_v1",
                    ev,
                )
            }
            other => Ok(FeishuInboundOutcome::DuplicateOrIgnored {
                reason: format!("unhandled Feishu event_type '{other}'"),
            }),
        }
    }

    fn parse_message_receive(
        &self,
        event_id: &str,
        tenant_key: Option<String>,
        create_time_ms: i64,
        ev: &Value,
    ) -> OmniResult<FeishuInboundOutcome> {
        let sender_obj = ev.get("sender");
        let sender_type = sender_obj
            .and_then(|s| s.get("sender_type"))
            .and_then(Value::as_str)
            .unwrap_or("user");
        if sender_type == "app" {
            return Ok(FeishuInboundOutcome::DuplicateOrIgnored {
                reason: "ignoring app/bot authored message".into(),
            });
        }
        let open_id = sender_obj
            .and_then(|s| s.get("sender_id"))
            .and_then(|id| id.get("open_id").or_else(|| id.get("user_id")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if self.bot_open_id.as_deref().is_some_and(|b| b == open_id) {
            return Ok(FeishuInboundOutcome::DuplicateOrIgnored {
                reason: "ignoring self bot open_id".into(),
            });
        }

        let msg = ev.get("message").ok_or_else(|| OmniError::MalformedWirePayload {
            platform: PlatformId::Feishu,
            reason: "im.message.receive_v1 missing 'message'".into(),
        })?;
        let message_id = msg.get("message_id").and_then(Value::as_str).unwrap_or("").to_string();
        let chat_id = msg.get("chat_id").and_then(Value::as_str).unwrap_or("").to_string();
        let chat_type = msg.get("chat_type").and_then(Value::as_str).unwrap_or("group");
        let msg_type = msg.get("message_type").and_then(Value::as_str).unwrap_or("text");
        let raw_content_str = msg.get("content").and_then(Value::as_str).unwrap_or("{}");
        let content_json: Value = serde_json::from_str(raw_content_str).unwrap_or_else(|_| json!({}));

        let (mentions, placeholder_map, self_mentioned) =
            extract_feishu_mentions(msg.get("mentions"), self.bot_open_id.as_deref());

        let (text, attachments) = decode_feishu_message_content(
            &message_id,
            msg_type,
            &content_json,
            &placeholder_map,
        );

        let root_id = msg.get("root_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let parent_id = msg.get("parent_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let thread_id = msg.get("thread_id").and_then(Value::as_str).map(ToOwned::to_owned);
        let thread = match (root_id, parent_id) {
            (Some(r), Some(p)) => ThreadContextIr::feishu_chain(r, p, thread_id),
            (Some(r), None) => ThreadContextIr::feishu_chain(r, r, thread_id),
            (None, Some(p)) => ThreadContextIr::flat_quote(p),
            (None, None) => ThreadContextIr::unthreaded(),
        };

        let is_p2p = chat_type == "p2p";
        let mut scope = ConversationScope::channel(
            PlatformId::Feishu,
            if is_p2p { ScopeKind::DirectMessage } else { ScopeKind::GroupChat },
            chat_id,
        );
        scope.workspace_id.clone_from(&tenant_key);
        scope.bot_mentioned = is_p2p || self_mentioned;

        let mut sender = SenderProfile::new(PlatformId::Feishu, open_id);
        sender.tenant_or_workspace_id = tenant_key;

        let event_uid = InboundEvent::compute_dedup_fingerprint(
            PlatformId::Feishu,
            event_id,
            &sender.platform_user_id,
            create_time_ms,
        );

        Ok(FeishuInboundOutcome::Event {
            event: Box::new(InboundEvent {
                event_uid,
                platform: PlatformId::Feishu,
                platform_event_id: event_id.to_string(),
                platform_message_id: (!message_id.is_empty()).then_some(message_id),
                timestamp_ms: create_time_ms,
                sender,
                scope,
                thread,
                payload: InboundPayload::Message {
                    text,
                    raw_markup_text: Some(raw_content_str.to_string()),
                    mentions,
                    attachments,
                },
                raw_attributes: BTreeMap::new(),
            }),
            sync_response_json: None,
        })
    }

    fn parse_card_callback_v2(
        &self,
        event_id: &str,
        tenant_key: Option<String>,
        create_time_ms: i64,
        ev: &Value,
    ) -> OmniResult<FeishuInboundOutcome> {
        let open_id = ev
            .get("operator")
            .and_then(|o| o.get("open_id").or_else(|| o.get("user_id")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ctx = ev.get("context");
        let open_msg_id = ctx
            .and_then(|c| c.get("open_message_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let open_chat_id = ctx
            .and_then(|c| c.get("open_chat_id"))
            .and_then(Value::as_str)
            .unwrap_or("card_ctx")
            .to_string();
        let action = ev.get("action").unwrap_or(&Value::Null);

        self.build_card_or_form_outcome(
            event_id,
            open_id,
            tenant_key,
            open_chat_id,
            open_msg_id,
            action,
            create_time_ms,
        )
    }

    fn parse_card_callback_v1(
        &self,
        root: &Value,
        fallback_now_ms: i64,
    ) -> OmniResult<FeishuInboundOutcome> {
        let open_id = root
            .get("open_id")
            .or_else(|| root.get("user_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let tenant_key = root.get("tenant_key").and_then(Value::as_str).map(ToOwned::to_owned);
        let open_msg_id = root
            .get("open_message_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let open_chat_id = root
            .get("open_chat_id")
            .and_then(Value::as_str)
            .unwrap_or("card_ctx")
            .to_string();
        let uuid = root
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let action = root.get("action").unwrap_or(&Value::Null);

        self.build_card_or_form_outcome(
            &uuid,
            open_id,
            tenant_key,
            open_chat_id,
            open_msg_id,
            action,
            fallback_now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_card_or_form_outcome(
        &self,
        event_id: &str,
        open_id: String,
        tenant_key: Option<String>,
        chat_id: String,
        open_msg_id: Option<String>,
        action: &Value,
        now_ms: i64,
    ) -> OmniResult<FeishuInboundOutcome> {
        let mut sender = SenderProfile::new(PlatformId::Feishu, open_id);
        sender.tenant_or_workspace_id.clone_from(&tenant_key);
        let mut scope = ConversationScope::channel(PlatformId::Feishu, ScopeKind::GroupChat, chat_id);
        scope.workspace_id = tenant_key;
        scope.bot_mentioned = true;

        let val_obj = action.get("value");
        let card_id = val_obj
            .and_then(|v| v.get("card_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let action_id = val_obj
            .and_then(|v| v.get("action_id"))
            .or_else(|| action.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("card_action")
            .to_string();

        // Check if Feishu Form Container (`form_value`) was submitted.
        if let Some(form_obj) = action.get("form_value").and_then(Value::as_object) {
            let fields: BTreeMap<String, Value> =
                form_obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let uid = InboundEvent::compute_dedup_fingerprint(
                PlatformId::Feishu,
                event_id,
                &sender.platform_user_id,
                now_ms,
            );
            return Ok(FeishuInboundOutcome::Event {
                event: Box::new(InboundEvent {
                    event_uid: uid,
                    platform: PlatformId::Feishu,
                    platform_event_id: event_id.to_string(),
                    platform_message_id: open_msg_id.clone(),
                    timestamp_ms: now_ms,
                    sender,
                    scope,
                    thread: ThreadContextIr::unthreaded(),
                    payload: InboundPayload::ModalSubmit(ModalSubmission {
                        callback_id: action_id,
                        fields,
                        private_metadata: card_id,
                        source_message_id: open_msg_id,
                        interaction_token: None,
                    }),
                    raw_attributes: BTreeMap::new(),
                }),
                sync_response_json: Some(json!({})),
            });
        }

        let mut params = BTreeMap::new();
        if let Some(p_obj) = val_obj.and_then(|v| v.get("params")).and_then(Value::as_object) {
            for (k, v) in p_obj {
                if let Some(s) = v.as_str() {
                    params.insert(k.clone(), s.to_string());
                }
            }
        }
        let mut selected = Vec::new();
        if let Some(opt) = action.get("option").and_then(Value::as_str) {
            selected.push(opt.to_string());
        }

        let uid = InboundEvent::compute_dedup_fingerprint(
            PlatformId::Feishu,
            event_id,
            &sender.platform_user_id,
            now_ms,
        );

        Ok(FeishuInboundOutcome::Event {
            event: Box::new(InboundEvent {
                event_uid: uid,
                platform: PlatformId::Feishu,
                platform_event_id: event_id.to_string(),
                platform_message_id: open_msg_id.clone(),
                timestamp_ms: now_ms,
                sender,
                scope,
                thread: ThreadContextIr::unthreaded(),
                payload: InboundPayload::CardAction(CardActionCallback {
                    action_id,
                    card_id,
                    selected_values: selected,
                    state_payload: params,
                    signed_token: None,
                    source_message_id: open_msg_id,
                    interaction_token: None,
                    response_url: None,
                }),
                raw_attributes: BTreeMap::new(),
            }),
            sync_response_json: Some(json!({})),
        })
    }

    fn parse_reaction_event(
        &self,
        event_id: &str,
        tenant_key: Option<String>,
        create_time_ms: i64,
        added: bool,
        ev: &Value,
    ) -> OmniResult<FeishuInboundOutcome> {
        let msg_id = ev.get("message_id").and_then(Value::as_str).unwrap_or("").to_string();
        let emoji = ev
            .get("reaction_type")
            .and_then(|r| r.get("emoji_type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let open_id = ev
            .get("user_id")
            .and_then(|u| u.get("open_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if open_id.is_empty() || msg_id.is_empty() {
            return Ok(FeishuInboundOutcome::DuplicateOrIgnored {
                reason: "reaction missing user_id or message_id".into(),
            });
        }

        let mut sender = SenderProfile::new(PlatformId::Feishu, open_id);
        sender.tenant_or_workspace_id.clone_from(&tenant_key);
        let mut scope = ConversationScope::channel(PlatformId::Feishu, ScopeKind::GroupChat, &msg_id);
        scope.workspace_id = tenant_key;

        let uid = InboundEvent::compute_dedup_fingerprint(
            PlatformId::Feishu,
            event_id,
            &sender.platform_user_id,
            create_time_ms,
        );
        Ok(FeishuInboundOutcome::Event {
            event: Box::new(InboundEvent {
                event_uid: uid,
                platform: PlatformId::Feishu,
                platform_event_id: event_id.to_string(),
                platform_message_id: None,
                timestamp_ms: create_time_ms,
                sender,
                scope,
                thread: ThreadContextIr::unthreaded(),
                payload: InboundPayload::Reaction(ReactionDelta {
                    target_message_id: msg_id,
                    emoji,
                    added,
                }),
                raw_attributes: BTreeMap::new(),
            }),
            sync_response_json: None,
        })
    }

    /// Build synchronous HTTP response JSON for Feishu `card.action.trigger` callbacks
    /// (toast banner and optional immediate raw card replacement).
    pub fn build_card_callback_response(ack: &CallbackAck) -> OmniResult<Value> {
        let mut resp = serde_json::Map::new();
        if let Some(notice) = &ack.toast_notice {
            resp.insert(
                "toast".into(),
                json!({
                    "type": if ack.is_error { "error" } else { "info" },
                    "content": notice,
                }),
            );
        }
        if let Some(card) = &ack.replacement_card {
            let compiled = FeishuCardCompiler::compile(card)?;
            resp.insert(
                "card".into(),
                json!({
                    "type": "raw",
                    "data": compiled.card_json,
                }),
            );
        }
        Ok(Value::Object(resp))
    }
}

fn extract_feishu_mentions(
    mentions_val: Option<&Value>,
    bot_open_id: Option<&str>,
) -> (Vec<MentionTarget>, BTreeMap<String, String>, bool) {
    let mut targets = Vec::new();
    let mut placeholder_map = BTreeMap::new();
    let mut self_mentioned = false;

    if let Some(arr) = mentions_val.and_then(Value::as_array) {
        for m in arr {
            let key = m.get("key").and_then(Value::as_str).unwrap_or("");
            let name = m.get("name").and_then(Value::as_str).unwrap_or("");
            let oid = m
                .get("id")
                .and_then(|i| i.get("open_id").or_else(|| i.get("user_id")))
                .and_then(Value::as_str)
                .unwrap_or("");
            let is_self = bot_open_id.is_some_and(|b| b == oid);
            if is_self {
                self_mentioned = true;
            }
            if !key.is_empty() {
                placeholder_map.insert(
                    key.to_string(),
                    if is_self { String::new() } else { format!("@{name}") },
                );
            }
            if !oid.is_empty() {
                targets.push(MentionTarget {
                    user_id: oid.to_string(),
                    display_text: (!name.is_empty()).then(|| name.to_string()),
                    is_self_bot: is_self,
                    char_offset: None,
                });
            }
        }
    }
    (targets, placeholder_map, self_mentioned)
}

fn decode_feishu_message_content(
    message_id: &str,
    msg_type: &str,
    content: &Value,
    placeholders: &BTreeMap<String, String>,
) -> (String, Vec<AttachmentDescriptor>) {
    match msg_type {
        "text" => {
            let mut txt = content.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            for (placeholder, replacement) in placeholders {
                txt = txt.replace(placeholder, replacement);
            }
            (txt.trim().to_string(), Vec::new())
        }
        "post" => {
            let (md, atts) = flatten_feishu_post_blocks(message_id, content, placeholders);
            (md, atts)
        }
        "image" => {
            let img_key = content.get("image_key").and_then(Value::as_str).unwrap_or("").to_string();
            let att = AttachmentDescriptor {
                attachment_id: format!("fs_img:{message_id}"),
                filename: format!("{img_key}.png"),
                mime_type: "image/png".into(),
                modality: MediaModality::Image,
                size_bytes: None,
                source_url: None,
                platform_file_key: Some(img_key),
                sha256_hex: None,
                width: None,
                height: None,
                duration_ms: None,
                requires_authenticated_fetch: true,
            };
            (String::new(), vec![att])
        }
        "file" | "audio" | "media" => {
            let file_key = content.get("file_key").and_then(Value::as_str).unwrap_or("").to_string();
            let file_name = content
                .get("file_name")
                .and_then(Value::as_str)
                .unwrap_or(&file_key)
                .to_string();
            let mime = match msg_type {
                "audio" => "audio/ogg",
                "media" => "video/mp4",
                _ => "application/octet-stream",
            };
            let att = AttachmentDescriptor {
                attachment_id: format!("fs_file:{message_id}"),
                filename: file_name,
                mime_type: mime.into(),
                modality: MediaModality::from_mime(mime),
                size_bytes: None,
                source_url: None,
                platform_file_key: Some(file_key),
                sha256_hex: None,
                width: None,
                height: None,
                duration_ms: content.get("duration").and_then(Value::as_u64),
                requires_authenticated_fetch: true,
            };
            (String::new(), vec![att])
        }
        _ => (content.to_string(), Vec::new()),
    }
}

fn flatten_feishu_post_blocks(
    message_id: &str,
    content: &Value,
    placeholders: &BTreeMap<String, String>,
) -> (String, Vec<AttachmentDescriptor>) {
    // Feishu `post` may either have `{ "title": ..., "content": [[...]] }` directly or nested under locale `"zh_cn"` / `"en_us"`.
    let post_root = if content.get("content").is_some() {
        content
    } else {
        content
            .as_object()
            .and_then(|m| m.values().find(|v| v.get("content").is_some()))
            .unwrap_or(content)
    };

    let mut lines = Vec::new();
    let mut attachments = Vec::new();

    if let Some(title) = post_root.get("title").and_then(Value::as_str)
        && !title.trim().is_empty()
    {
        lines.push(format!("**{}**", title.trim()));
    }

    if let Some(paragraphs) = post_root.get("content").and_then(Value::as_array) {
        for para in paragraphs {
            let Some(nodes) = para.as_array() else { continue };
            let mut para_buf = String::new();
            for node in nodes {
                let tag = node.get("tag").and_then(Value::as_str).unwrap_or("");
                match tag {
                    "text" => {
                        let mut t = node.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                        for (ph, rep) in placeholders {
                            t = t.replace(ph, rep);
                        }
                        para_buf.push_str(&t);
                    }
                    "a" => {
                        let label = node.get("text").and_then(Value::as_str).unwrap_or("link");
                        let href = node.get("href").and_then(Value::as_str).unwrap_or("");
                        para_buf.push_str(&format!("[{label}]({href})"));
                    }
                    "at" => {
                        let uname = node.get("user_name").and_then(Value::as_str).unwrap_or("user");
                        para_buf.push_str(&format!("@{uname}"));
                    }
                    "code_block" => {
                        let lang = node.get("language").and_then(Value::as_str).unwrap_or("");
                        let code = node.get("text").and_then(Value::as_str).unwrap_or("");
                        para_buf.push_str(&format!("\n```{lang}\n{code}\n```\n"));
                    }
                    "img" => {
                        if let Some(ikey) = node.get("image_key").and_then(Value::as_str) {
                            attachments.push(AttachmentDescriptor {
                                attachment_id: format!("fs_post_img:{message_id}:{}", attachments.len()),
                                filename: format!("{ikey}.png"),
                                mime_type: "image/png".into(),
                                modality: MediaModality::Image,
                                size_bytes: None,
                                source_url: None,
                                platform_file_key: Some(ikey.to_string()),
                                sha256_hex: None,
                                width: None,
                                height: None,
                                duration_ms: None,
                                requires_authenticated_fetch: true,
                            });
                        }
                    }
                    _ => {}
                }
            }
            if !para_buf.trim().is_empty() {
                lines.push(para_buf.trim().to_string());
            }
        }
    }
    (lines.join("\n"), attachments)
}
