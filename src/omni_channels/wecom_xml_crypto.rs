use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::card_ast::constant_time_eq;
use super::envelope::{
    AttachmentDescriptor, CardActionCallback, ConversationScope, InboundEvent, InboundPayload,
    MediaModality, ScopeKind, SenderProfile,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::thread_context::ThreadContextIr;

/// Safe, XXE-proof pure-Rust WeCom callback `<xml>...</xml>` flat/nested element extractor.
///
/// Supports both `<Tag><![CDATA[raw text]]></Tag>` and `<Tag>escaped text</Tag>` while strictly
/// rejecting `<!DOCTYPE` and `<!ENTITY` declarations to prevent XML External Entity attacks.
pub fn parse_wecom_xml(raw_xml: &str) -> OmniResult<BTreeMap<String, String>> {
    let trimmed = raw_xml.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.contains("<!DOCTYPE") || upper.contains("<!ENTITY") {
        return Err(OmniError::MalformedWirePayload {
            platform: PlatformId::WeCom,
            reason: "XML DOCTYPE/ENTITY declarations are forbidden (XXE protection)".into(),
        });
    }

    let Some(xml_open) = trimmed.find("<xml>") else {
        return Err(OmniError::MalformedWirePayload {
            platform: PlatformId::WeCom,
            reason: "missing root <xml> start tag".into(),
        });
    };
    let Some(xml_close_rel) = trimmed[xml_open + 5..].rfind("</xml>") else {
        return Err(OmniError::MalformedWirePayload {
            platform: PlatformId::WeCom,
            reason: "missing root </xml> closing tag".into(),
        });
    };

    let mut fields = BTreeMap::new();
    let inner = &trimmed[xml_open + 5..xml_open + 5 + xml_close_rel];
    extract_xml_children(inner, "", &mut fields)?;
    Ok(fields)
}

fn extract_xml_children(
    mut cursor: &str,
    prefix: &str,
    out: &mut BTreeMap<String, String>,
) -> OmniResult<()> {
    while let Some(lt) = cursor.find('<') {
        let after_lt = &cursor[lt + 1..];
        if after_lt.starts_with("!--") {
            let Some(end_c) = after_lt.find("-->") else {
                return Err(OmniError::MalformedWirePayload {
                    platform: PlatformId::WeCom,
                    reason: "unclosed XML comment".into(),
                });
            };
            cursor = &after_lt[end_c + 3..];
            continue;
        }
        let Some(gt) = after_lt.find('>') else {
            return Err(OmniError::MalformedWirePayload {
                platform: PlatformId::WeCom,
                reason: "unclosed XML element tag".into(),
            });
        };
        let raw_tag = after_lt[..gt].trim();
        if raw_tag.is_empty() || raw_tag.starts_with('/') {
            return Err(OmniError::MalformedWirePayload {
                platform: PlatformId::WeCom,
                reason: format!("unexpected XML tag '<{raw_tag}>'"),
            });
        }
        if let Some(self_closed) = raw_tag.strip_suffix('/') {
            let key = scoped_xml_key(prefix, self_closed.trim());
            out.insert(key, String::new());
            cursor = &after_lt[gt + 1..];
            continue;
        }

        let tag_name = raw_tag.split_whitespace().next().unwrap_or(raw_tag);
        let close_needle = format!("</{tag_name}>");
        let body_start = &after_lt[gt + 1..];
        let Some(close_idx) = body_start.find(&close_needle) else {
            return Err(OmniError::MalformedWirePayload {
                platform: PlatformId::WeCom,
                reason: format!("missing closing tag '{close_needle}'"),
            });
        };

        let raw_val = body_start[..close_idx].trim();
        let scoped = scoped_xml_key(prefix, tag_name);

        if let Some(cdata_inner) = raw_val
            .strip_prefix("<![CDATA[")
            .and_then(|s| s.strip_suffix("]]>"))
        {
            out.insert(scoped, cdata_inner.to_string());
        } else if raw_val.starts_with('<') && !raw_val.starts_with("<![CDATA[") {
            extract_xml_children(raw_val, &scoped, out)?;
        } else {
            out.insert(scoped, unescape_xml_entities(raw_val));
        }

        cursor = &body_start[close_idx + close_needle.len()..];
    }
    Ok(())
}

fn scoped_xml_key(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

fn unescape_xml_entities(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Encode key-value pairs into a canonical WeCom `<xml>` response envelope using CDATA sections.
pub fn encode_wecom_xml(fields: &[(&str, &str)]) -> String {
    let mut out = String::from("<xml>");
    for (tag, val) in fields {
        let is_numeric = !val.is_empty() && val.bytes().all(|b| b.is_ascii_digit());
        if is_numeric && matches!(*tag, "CreateTime" | "MsgId" | "AgentID") {
            out.push_str(&format!("<{tag}>{val}</{tag}>"));
        } else {
            let safe_cdata = val.replace("]]>", "]]]]><![CDATA[>");
            out.push_str(&format!("<{tag}><![CDATA[{safe_cdata}]]></{tag}>"));
        }
    }
    out.push_str("</xml>");
    out
}

/// WeCom callback query signature verifier (`msg_signature` over sorted `[token, timestamp, nonce, payload]`).
///
/// Supports SHA-256 (`sha256` signature mode) as well as pure-Rust FIPS 180-4 SHA-1 compatibility
/// required by standard Enterprise WeChat callback verification endpoints!
#[derive(Debug, Clone)]
pub struct WeComCallbackVerifier {
    token: String,
    max_skew_seconds: i64,
}

impl WeComCallbackVerifier {
    pub fn new(token: impl Into<String>, max_skew_seconds: i64) -> Self {
        Self {
            token: token.into(),
            max_skew_seconds: max_skew_seconds.max(60),
        }
    }

    /// Compute standard WeCom sorted-tuple SHA-1 hex signature (40 hex chars).
    pub fn compute_sha1_signature(
        &self,
        timestamp: &str,
        nonce: &str,
        msg_or_echostr: &str,
    ) -> String {
        let mut items = [self.token.as_str(), timestamp, nonce, msg_or_echostr];
        items.sort_unstable();
        let joined = items.concat();
        sha1_hex(joined.as_bytes())
    }

    /// Compute SHA-256 hex signature (64 hex chars) for modern WeCom / proxy gateways.
    pub fn compute_sha256_signature(
        &self,
        timestamp: &str,
        nonce: &str,
        msg_or_echostr: &str,
    ) -> String {
        let mut items = [self.token.as_str(), timestamp, nonce, msg_or_echostr];
        items.sort_unstable();
        let mut hasher = Sha256::new();
        hasher.update(items.concat().as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    pub fn verify_signature(
        &self,
        provided_sig: &str,
        timestamp: &str,
        nonce: &str,
        msg_or_echostr: &str,
        now_ms: i64,
    ) -> OmniResult<()> {
        let ts_sec = timestamp.trim().parse::<i64>().map_err(|_| OmniError::SignatureMismatch {
            platform: PlatformId::WeCom,
            detail: "invalid WeCom timestamp query parameter".into(),
        })?;
        let skew = ((now_ms / 1_000) - ts_sec).abs();
        if skew > self.max_skew_seconds {
            return Err(OmniError::ReplayRejected {
                platform: PlatformId::WeCom,
                skew_seconds: skew,
                event_id: None,
            });
        }

        let clean_sig = provided_sig.trim().to_ascii_lowercase();
        let expected = if clean_sig.len() == 64 {
            self.compute_sha256_signature(timestamp, nonce, msg_or_echostr)
        } else {
            self.compute_sha1_signature(timestamp, nonce, msg_or_echostr)
        };

        if !constant_time_eq(clean_sig.as_bytes(), expected.as_bytes()) {
            return Err(OmniError::SignatureMismatch {
                platform: PlatformId::WeCom,
                detail: "WeCom callback msg_signature mismatch".into(),
            });
        }
        Ok(())
    }
}

/// Pure-Rust FIPS 180-4 SHA-1 implementation used strictly for WeCom legacy 40-char `msg_signature` compatibility.
fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

/// Normalize parsed WeCom XML fields or WeCom Group Robot JSON callback into an `InboundEvent`.
pub struct WeComWireParser;

impl WeComWireParser {
    pub fn parse_xml_fields(
        fields: &BTreeMap<String, String>,
        fallback_now_ms: i64,
    ) -> OmniResult<Option<InboundEvent>> {
        let from_user = fields
            .get("FromUserName")
            .cloned()
            .unwrap_or_default();
        if from_user.trim().is_empty() {
            return Err(OmniError::MalformedWirePayload {
                platform: PlatformId::WeCom,
                reason: "WeCom XML missing FromUserName".into(),
            });
        }
        let to_corp = fields.get("ToUserName").cloned();
        let create_time_ms = fields
            .get("CreateTime")
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&t| t > 0)
            .map(|sec| sec * 1_000)
            .unwrap_or(fallback_now_ms);
        let msg_type = fields.get("MsgType").map(String::as_str).unwrap_or("text");
        let msg_id = fields.get("MsgId").cloned().unwrap_or_default();

        let chat_id = fields
            .get("ChatId")
            .cloned()
            .unwrap_or_else(|| from_user.clone());
        let is_group = fields.contains_key("ChatId");

        let mut sender = SenderProfile::new(PlatformId::WeCom, from_user);
        sender.tenant_or_workspace_id.clone_from(&to_corp);

        let mut scope = ConversationScope::channel(
            PlatformId::WeCom,
            if is_group { ScopeKind::GroupChat } else { ScopeKind::DirectMessage },
            chat_id,
        );
        scope.workspace_id = to_corp;
        scope.bot_mentioned = true;

        let mut raw_attributes = BTreeMap::new();
        if let Some(agent_id) = fields.get("AgentID") {
            raw_attributes.insert("agent_id".into(), json!(agent_id));
        }

        match msg_type {
            "text" => {
                let content = fields.get("Content").cloned().unwrap_or_default();
                let ev_id = if msg_id.is_empty() {
                    format!("wc_txt:{}:{create_time_ms}", sender.platform_user_id)
                } else {
                    msg_id.clone()
                };
                let uid = InboundEvent::compute_dedup_fingerprint(
                    PlatformId::WeCom,
                    &ev_id,
                    &sender.platform_user_id,
                    create_time_ms,
                );
                Ok(Some(InboundEvent {
                    event_uid: uid,
                    platform: PlatformId::WeCom,
                    platform_event_id: ev_id,
                    platform_message_id: (!msg_id.is_empty()).then_some(msg_id),
                    timestamp_ms: create_time_ms,
                    sender,
                    scope,
                    thread: ThreadContextIr::unthreaded(),
                    payload: InboundPayload::Message {
                        text: content,
                        raw_markup_text: None,
                        mentions: Vec::new(),
                        attachments: Vec::new(),
                    },
                    raw_attributes,
                }))
            }
            "image" | "voice" | "video" | "file" => {
                let media_id = fields.get("MediaId").cloned().unwrap_or_default();
                let pic_url = fields.get("PicUrl").cloned();
                let transcript = fields.get("Recognition").cloned().unwrap_or_default();
                let mime = match msg_type {
                    "image" => "image/jpeg",
                    "voice" => "audio/amr",
                    "video" => "video/mp4",
                    _ => "application/octet-stream",
                };
                let ev_id = if msg_id.is_empty() { media_id.clone() } else { msg_id.clone() };
                let uid = InboundEvent::compute_dedup_fingerprint(
                    PlatformId::WeCom,
                    &ev_id,
                    &sender.platform_user_id,
                    create_time_ms,
                );
                Ok(Some(InboundEvent {
                    event_uid: uid,
                    platform: PlatformId::WeCom,
                    platform_event_id: ev_id,
                    platform_message_id: (!msg_id.is_empty()).then_some(msg_id),
                    timestamp_ms: create_time_ms,
                    sender,
                    scope,
                    thread: ThreadContextIr::unthreaded(),
                    payload: InboundPayload::Message {
                        text: transcript,
                        raw_markup_text: None,
                        mentions: Vec::new(),
                        attachments: vec![AttachmentDescriptor {
                            attachment_id: format!("wc_media:{media_id}"),
                            filename: fields
                                .get("FileName")
                                .cloned()
                                .unwrap_or_else(|| format!("{media_id}.{msg_type}")),
                            mime_type: mime.into(),
                            modality: MediaModality::from_mime(mime),
                            size_bytes: None,
                            source_url: pic_url,
                            platform_file_key: Some(media_id),
                            sha256_hex: None,
                            width: None,
                            height: None,
                            duration_ms: None,
                            requires_authenticated_fetch: true,
                        }],
                    },
                    raw_attributes,
                }))
            }
            "event" => {
                let event_kind = fields
                    .get("Event")
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(event_kind.as_str(), "click" | "template_card_event") {
                    let action_key = fields
                        .get("EventKey")
                        .cloned()
                        .unwrap_or_else(|| "wecom_card_click".into());
                    let task_id = fields.get("TaskId").cloned();
                    let response_code = fields.get("ResponseCode").cloned();
                    let ev_id = format!(
                        "wc_ev:{}:{action_key}:{create_time_ms}",
                        sender.platform_user_id
                    );
                    let uid = InboundEvent::compute_dedup_fingerprint(
                        PlatformId::WeCom,
                        &ev_id,
                        &sender.platform_user_id,
                        create_time_ms,
                    );
                    return Ok(Some(InboundEvent {
                        event_uid: uid,
                        platform: PlatformId::WeCom,
                        platform_event_id: ev_id,
                        platform_message_id: task_id.clone(),
                        timestamp_ms: create_time_ms,
                        sender,
                        scope,
                        thread: ThreadContextIr::unthreaded(),
                        payload: InboundPayload::CardAction(CardActionCallback {
                            action_id: action_key,
                            card_id: task_id.clone(),
                            selected_values: Vec::new(),
                            state_payload: BTreeMap::new(),
                            signed_token: None,
                            source_message_id: task_id,
                            interaction_token: response_code,
                            response_url: None,
                        }),
                        raw_attributes,
                    }));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Parse JSON callback payloads emitted by WeCom Smart Bot / JSON-mode webhook proxies.
    pub fn parse_json_payload(root: &Value, fallback_now_ms: i64) -> OmniResult<Option<InboundEvent>> {
        let from_user = root
            .get("from")
            .and_then(|f| f.get("userid"))
            .or_else(|| root.get("from_userid"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if from_user.is_empty() {
            return Err(OmniError::MalformedWirePayload {
                platform: PlatformId::WeCom,
                reason: "WeCom JSON payload missing from.userid".into(),
            });
        }
        let msgid = root.get("msgid").and_then(Value::as_str).unwrap_or("").to_string();
        let chatid = root
            .get("chatid")
            .and_then(Value::as_str)
            .unwrap_or(&from_user)
            .to_string();
        let chattype = root.get("chattype").and_then(Value::as_str).unwrap_or("single");
        let text = root
            .get("text")
            .and_then(|t| t.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let response_url = root.get("response_url").and_then(Value::as_str).map(ToOwned::to_owned);

        let sender = SenderProfile::new(PlatformId::WeCom, from_user);
        let mut scope = ConversationScope::channel(
            PlatformId::WeCom,
            if chattype == "group" { ScopeKind::GroupChat } else { ScopeKind::DirectMessage },
            chatid,
        );
        scope.bot_mentioned = true;

        let mut ev = InboundEvent::text_message(
            PlatformId::WeCom,
            &msgid,
            (!msgid.is_empty()).then_some(msgid.clone()),
            fallback_now_ms,
            sender,
            scope,
            ThreadContextIr::unthreaded(),
            text,
        );
        if let Some(rurl) = response_url {
            ev.raw_attributes.insert("response_url".into(), json!(rurl));
        }
        Ok(Some(ev))
    }
}
