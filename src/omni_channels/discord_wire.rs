use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::card_ast::SignedCallbackClaims;
use super::card_discord::DiscordCardCompiler;
use super::envelope::{
    AttachmentDescriptor, CallbackAck, CardActionCallback, CommandInvocation, ConversationScope,
    InboundEvent, InboundPayload, MediaModality, MentionTarget, ModalSubmission, ScopeKind,
    SenderProfile,
};
use super::error::{OmniError, OmniResult, PlatformId};
use super::thread_context::ThreadContextIr;

/// Discord epoch offset (`2015-01-01T00:00:00Z` in milliseconds).
pub const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// Discord MessageFlag bit for ephemeral interaction replies (`1 << 6`).
pub const DISCORD_FLAG_EPHEMERAL: u64 = 1 << 6;

pub mod interaction_type {
    pub const PING: u8 = 1;
    pub const APPLICATION_COMMAND: u8 = 2;
    pub const MESSAGE_COMPONENT: u8 = 3;
    pub const MODAL_SUBMIT: u8 = 5;
}

pub mod callback_type {
    pub const PONG: u8 = 1;
    pub const CHANNEL_MESSAGE_WITH_SOURCE: u8 = 4;
    pub const DEFERRED_CHANNEL_MESSAGE_WITH_SOURCE: u8 = 5;
    pub const DEFERRED_UPDATE_MESSAGE: u8 = 6;
    pub const UPDATE_MESSAGE: u8 = 7;
}

pub mod channel_type {
    pub const GUILD_TEXT: u8 = 0;
    pub const DM: u8 = 1;
    pub const GROUP_DM: u8 = 3;
    pub const PUBLIC_THREAD: u8 = 11;
    pub const PRIVATE_THREAD: u8 = 12;
    pub const GUILD_FORUM: u8 = 15;
}

/// Outcome of parsing an inbound Discord Interaction HTTP webhook or Gateway payload.
#[derive(Debug, Clone, PartialEq)]
pub enum DiscordInboundOutcome {
    PingPong,
    IgnoredBotMessage,
    Interaction {
        event: Box<InboundEvent>,
        immediate_ack_json: Value,
    },
    GatewayMessage(Box<InboundEvent>),
}

/// Extract millisecond UTC timestamp embedded inside a 64-bit Discord Snowflake ID.
pub fn snowflake_to_timestamp_ms(snowflake: &str) -> Option<i64> {
    let raw = snowflake.trim().parse::<u64>().ok()?;
    Some(((raw >> 22) as i64).saturating_add(DISCORD_EPOCH_MS))
}

/// Parser & response builder for Discord Interactions (v10) and Gateway `MESSAGE_CREATE` events.
pub struct DiscordWireParser {
    pub bot_user_id: Option<String>,
}

impl DiscordWireParser {
    pub fn new(bot_user_id: Option<String>) -> Self {
        Self { bot_user_id }
    }

    pub fn parse_interaction(
        &self,
        root: &Value,
        custom_id_lookup: &BTreeMap<String, SignedCallbackClaims>,
        fallback_now_ms: i64,
    ) -> OmniResult<DiscordInboundOutcome> {
        let itype = root.get("type").and_then(Value::as_u64).unwrap_or(0) as u8;
        if itype == interaction_type::PING {
            return Ok(DiscordInboundOutcome::PingPong);
        }

        let interaction_id = root
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| OmniError::MalformedWirePayload {
                platform: PlatformId::Discord,
                reason: "Discord interaction missing 'id'".into(),
            })?
            .to_string();
        let interaction_token = root
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let app_id = root
            .get("application_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let timestamp_ms = snowflake_to_timestamp_ms(&interaction_id).unwrap_or(fallback_now_ms);
        let guild_id = root.get("guild_id").and_then(Value::as_str).map(ToOwned::to_owned);
        let channel_id = root
            .get("channel_id")
            .or_else(|| root.get("channel").and_then(|c| c.get("id")))
            .and_then(Value::as_str)
            .unwrap_or("dm")
            .to_string();
        let chan_type = root
            .get("channel")
            .and_then(|c| c.get("type"))
            .and_then(Value::as_u64)
            .unwrap_or(if guild_id.is_some() { 0 } else { 1 }) as u8;

        let user_obj = root
            .get("member")
            .and_then(|m| m.get("user"))
            .or_else(|| root.get("user"))
            .ok_or_else(|| OmniError::MalformedWirePayload {
                platform: PlatformId::Discord,
                reason: "Discord interaction missing user/member.user".into(),
            })?;

        let sender = parse_discord_user(user_obj, guild_id.clone(), root.get("locale").and_then(Value::as_str));
        let scope = build_discord_scope(&channel_id, chan_type, guild_id, true);
        let thread = if matches!(chan_type, channel_type::PUBLIC_THREAD | channel_type::PRIVATE_THREAD) {
            let topic = root
                .get("channel")
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            ThreadContextIr::discord_thread(&channel_id, None, topic)
        } else {
            ThreadContextIr::unthreaded()
        };

        let token_handle = format!("{app_id}:{interaction_id}:{interaction_token}");
        let data = root.get("data").unwrap_or(&Value::Null);

        match itype {
            interaction_type::APPLICATION_COMMAND => {
                let cmd_name = data.get("name").and_then(Value::as_str).unwrap_or("command").to_string();
                let mut options_map = BTreeMap::new();
                let mut arg_tokens = Vec::new();
                flatten_command_options(data.get("options"), "", &mut options_map, &mut arg_tokens);

                Ok(build_discord_interaction_outcome(
                    interaction_id,
                    None,
                    timestamp_ms,
                    sender,
                    scope,
                    thread,
                    InboundPayload::Command(CommandInvocation {
                        command_name: cmd_name,
                        raw_args: arg_tokens.join(" "),
                        parsed_options: options_map,
                        response_url: None,
                        interaction_token: Some(token_handle),
                    }),
                    json!({ "type": callback_type::DEFERRED_CHANNEL_MESSAGE_WITH_SOURCE }),
                ))
            }
            interaction_type::MESSAGE_COMPONENT => {
                let custom_id = data.get("custom_id").and_then(Value::as_str).unwrap_or("");
                let (card_id, action_id, params) = resolve_discord_custom_id(custom_id, custom_id_lookup);
                let selected_values: Vec<String> = data
                    .get("values")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect())
                    .unwrap_or_default();
                let msg_id = root.get("message").and_then(|m| m.get("id")).and_then(Value::as_str).map(ToOwned::to_owned);

                Ok(build_discord_interaction_outcome(
                    interaction_id,
                    msg_id.clone(),
                    timestamp_ms,
                    sender,
                    scope,
                    thread,
                    InboundPayload::CardAction(CardActionCallback {
                        action_id,
                        card_id,
                        selected_values,
                        state_payload: params,
                        signed_token: None,
                        source_message_id: msg_id,
                        interaction_token: Some(token_handle),
                        response_url: None,
                    }),
                    json!({ "type": callback_type::DEFERRED_UPDATE_MESSAGE }),
                ))
            }
            interaction_type::MODAL_SUBMIT => {
                let callback_id = data.get("custom_id").and_then(Value::as_str).unwrap_or("").to_string();
                let mut fields = BTreeMap::new();
                if let Some(rows) = data.get("components").and_then(Value::as_array) {
                    for row in rows {
                        if let Some(comps) = row.get("components").and_then(Value::as_array) {
                            for comp in comps {
                                if let (Some(cid), Some(val)) = (comp.get("custom_id").and_then(Value::as_str), comp.get("value")) {
                                    fields.insert(cid.to_string(), val.clone());
                                }
                            }
                        }
                    }
                }
                Ok(build_discord_interaction_outcome(
                    interaction_id,
                    None,
                    timestamp_ms,
                    sender,
                    scope,
                    thread,
                    InboundPayload::ModalSubmit(ModalSubmission {
                        callback_id,
                        fields,
                        private_metadata: None,
                        source_message_id: None,
                        interaction_token: Some(token_handle),
                    }),
                    json!({
                        "type": callback_type::DEFERRED_CHANNEL_MESSAGE_WITH_SOURCE,
                        "data": { "flags": DISCORD_FLAG_EPHEMERAL }
                    }),
                ))
            }
            other => Err(OmniError::MalformedWirePayload {
                platform: PlatformId::Discord,
                reason: format!("unsupported Discord interaction type {other}"),
            }),
        }
    }

    /// Parse a Discord Gateway / REST `MESSAGE_CREATE` JSON object into `InboundEvent`.
    pub fn parse_message_create(
        &self,
        msg: &Value,
        fallback_now_ms: i64,
    ) -> OmniResult<DiscordInboundOutcome> {
        let author = msg.get("author").ok_or_else(|| OmniError::MalformedWirePayload {
            platform: PlatformId::Discord,
            reason: "Discord message missing 'author'".into(),
        })?;
        let is_bot = author.get("bot").and_then(Value::as_bool).unwrap_or(false);
        let author_id = author.get("id").and_then(Value::as_str).unwrap_or("");
        if is_bot || self.bot_user_id.as_deref().is_some_and(|b| b == author_id) {
            return Ok(DiscordInboundOutcome::IgnoredBotMessage);
        }

        let msg_id = msg.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let channel_id = msg.get("channel_id").and_then(Value::as_str).unwrap_or("").to_string();
        let guild_id = msg.get("guild_id").and_then(Value::as_str).map(ToOwned::to_owned);
        let chan_type = msg.get("channel_type").and_then(Value::as_u64).unwrap_or(
            if guild_id.is_some() { 0 } else { 1 },
        ) as u8;
        let timestamp_ms = snowflake_to_timestamp_ms(&msg_id).unwrap_or(fallback_now_ms);

        let raw_content = msg.get("content").and_then(Value::as_str).unwrap_or("");
        let (clean_text, mentions, self_mentioned) =
            extract_discord_mentions(raw_content, msg.get("mentions"), self.bot_user_id.as_deref());

        let sender = parse_discord_user(author, guild_id.clone(), None);
        let scope = build_discord_scope(
            &channel_id,
            chan_type,
            guild_id,
            chan_type == channel_type::DM || self_mentioned,
        );

        let ref_msg_id = msg
            .get("message_reference")
            .and_then(|r| r.get("message_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let thread = if matches!(chan_type, channel_type::PUBLIC_THREAD | channel_type::PRIVATE_THREAD)
            || msg.get("thread").is_some()
        {
            let thread_cid = msg
                .get("thread")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .unwrap_or(&channel_id);
            let topic = msg
                .get("thread")
                .and_then(|t| t.get("name"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            ThreadContextIr::discord_thread(thread_cid, ref_msg_id, topic)
        } else if let Some(parent_id) = ref_msg_id {
            ThreadContextIr::flat_quote(parent_id)
        } else {
            ThreadContextIr::unthreaded()
        };

        let attachments = parse_discord_attachments(msg.get("attachments"));
        let event_uid = InboundEvent::compute_dedup_fingerprint(
            PlatformId::Discord,
            &msg_id,
            &sender.platform_user_id,
            timestamp_ms,
        );

        Ok(DiscordInboundOutcome::GatewayMessage(Box::new(InboundEvent {
            event_uid,
            platform: PlatformId::Discord,
            platform_event_id: msg_id.clone(),
            platform_message_id: (!msg_id.is_empty()).then_some(msg_id),
            timestamp_ms,
            sender,
            scope,
            thread,
            payload: InboundPayload::Message {
                text: clean_text,
                raw_markup_text: Some(raw_content.to_string()),
                mentions,
                attachments,
            },
            raw_attributes: BTreeMap::new(),
        })))
    }

    pub fn build_interaction_ack_payload(
        ack: &CallbackAck,
        compiler: &DiscordCardCompiler,
    ) -> OmniResult<Value> {
        if ack.defer_update {
            return Ok(json!({ "type": callback_type::DEFERRED_UPDATE_MESSAGE }));
        }
        if let Some(card) = &ack.replacement_card {
            let compiled = compiler.compile(card)?;
            let mut data = serde_json::Map::new();
            if compiled.flags != 0 {
                data.insert("flags".into(), json!(compiled.flags));
            }
            if !compiled.embeds.is_empty() {
                data.insert("embeds".into(), json!(compiled.embeds));
            }
            if !compiled.components.is_empty() {
                data.insert("components".into(), json!(compiled.components));
            }
            return Ok(json!({
                "type": callback_type::UPDATE_MESSAGE,
                "data": Value::Object(data),
            }));
        }
        Ok(json!({
            "type": callback_type::CHANNEL_MESSAGE_WITH_SOURCE,
            "data": {
                "content": ack.toast_notice.as_deref().unwrap_or("Done."),
                "flags": DISCORD_FLAG_EPHEMERAL,
            }
        }))
    }
}

fn parse_discord_user(user: &Value, guild_id: Option<String>, locale: Option<&str>) -> SenderProfile {
    let uid = user.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let mut profile = SenderProfile::new(PlatformId::Discord, uid);
    profile.username = user.get("username").and_then(Value::as_str).map(ToOwned::to_owned);
    profile.display_name = user
        .get("global_name")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| profile.username.clone());
    profile.tenant_or_workspace_id = guild_id;
    profile.is_bot = user.get("bot").and_then(Value::as_bool).unwrap_or(false);
    profile.locale = locale.map(ToOwned::to_owned);
    profile
}

fn build_discord_scope(
    channel_id: &str,
    chan_type: u8,
    guild_id: Option<String>,
    bot_mentioned: bool,
) -> ConversationScope {
    let kind = match chan_type {
        channel_type::DM => ScopeKind::DirectMessage,
        channel_type::GROUP_DM => ScopeKind::GroupChat,
        channel_type::PUBLIC_THREAD | channel_type::GUILD_FORUM => ScopeKind::ForumTopic,
        channel_type::PRIVATE_THREAD => ScopeKind::PrivateChannel,
        _ => ScopeKind::PublicChannel,
    };
    let mut scope = ConversationScope::channel(PlatformId::Discord, kind, channel_id);
    scope.workspace_id = guild_id;
    scope.bot_mentioned = bot_mentioned;
    scope
}

fn flatten_command_options(
    opts_val: Option<&Value>,
    prefix: &str,
    out_map: &mut BTreeMap<String, Value>,
    arg_tokens: &mut Vec<String>,
) {
    let Some(arr) = opts_val.and_then(Value::as_array) else { return };
    for opt in arr {
        let name = opt.get("name").and_then(Value::as_str).unwrap_or("");
        let opt_type = opt.get("type").and_then(Value::as_u64).unwrap_or(3);
        let scoped = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}.{name}")
        };
        // Option types 1 (SUB_COMMAND) and 2 (SUB_COMMAND_GROUP) carry nested `options`.
        if opt_type == 1 || opt_type == 2 {
            arg_tokens.push(name.to_string());
            flatten_command_options(opt.get("options"), &scoped, out_map, arg_tokens);
        } else if let Some(val) = opt.get("value") {
            if let Some(s) = val.as_str() {
                arg_tokens.push(format!("{name}={s}"));
            } else {
                arg_tokens.push(format!("{name}={val}"));
            }
            out_map.insert(scoped, val.clone());
        }
    }
}

fn resolve_discord_custom_id(
    custom_id: &str,
    lookup: &BTreeMap<String, SignedCallbackClaims>,
) -> (Option<String>, String, BTreeMap<String, String>) {
    if let Some(claims) = lookup.get(custom_id) {
        return (
            Some(claims.card_id.clone()),
            claims.action_id.clone(),
            claims.params.clone(),
        );
    }
    if let Some(rest) = custom_id.strip_prefix("oc:")
        && let Some((cid, aid)) = rest.split_once(':')
    {
        return (Some(cid.to_string()), aid.to_string(), BTreeMap::new());
    }
    (None, custom_id.to_string(), BTreeMap::new())
}

fn extract_discord_mentions(
    raw: &str,
    mentions_arr: Option<&Value>,
    bot_user_id: Option<&str>,
) -> (String, Vec<MentionTarget>, bool) {
    let mut targets = Vec::new();
    let mut self_mentioned = false;

    if let Some(arr) = mentions_arr.and_then(Value::as_array) {
        for m in arr {
            if let Some(uid) = m.get("id").and_then(Value::as_str) {
                let is_self = bot_user_id.is_some_and(|b| b == uid);
                if is_self {
                    self_mentioned = true;
                }
                targets.push(MentionTarget {
                    user_id: uid.to_string(),
                    display_text: m.get("username").and_then(Value::as_str).map(ToOwned::to_owned),
                    is_self_bot: is_self,
                    char_offset: None,
                });
            }
        }
    }

    let mut clean = raw.to_string();
    if let Some(bot_id) = bot_user_id {
        for pat in [format!("<@{bot_id}>"), format!("<@!{bot_id}>")] {
            if clean.contains(&pat) {
                self_mentioned = true;
            }
            if let Some(stripped) = clean.trim_start().strip_prefix(&pat) {
                clean = stripped.trim_start_matches([':', ',', ' ']).to_string();
            }
        }
    }
    (clean, targets, self_mentioned)
}

fn parse_discord_attachments(att_val: Option<&Value>) -> Vec<AttachmentDescriptor> {
    let Some(arr) = att_val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let filename = item.get("filename").and_then(Value::as_str).unwrap_or(&id).to_string();
        let mime = item
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_string();
        out.push(AttachmentDescriptor {
            attachment_id: id,
            filename,
            modality: MediaModality::from_mime(&mime),
            mime_type: mime,
            size_bytes: item.get("size").and_then(Value::as_u64),
            source_url: item.get("url").and_then(Value::as_str).map(ToOwned::to_owned),
            platform_file_key: None,
            sha256_hex: None,
            width: item.get("width").and_then(Value::as_u64).map(|v| v as u32),
            height: item.get("height").and_then(Value::as_u64).map(|v| v as u32),
            duration_ms: item
                .get("duration_secs")
                .and_then(Value::as_f64)
                .map(|s| (s * 1_000.0) as u64),
            requires_authenticated_fetch: false,
        });
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_discord_interaction_outcome(
    interaction_id: String,
    platform_message_id: Option<String>,
    timestamp_ms: i64,
    sender: SenderProfile,
    scope: ConversationScope,
    thread: ThreadContextIr,
    payload: InboundPayload,
    immediate_ack_json: Value,
) -> DiscordInboundOutcome {
    let event_uid = InboundEvent::compute_dedup_fingerprint(
        PlatformId::Discord,
        &interaction_id,
        &sender.platform_user_id,
        timestamp_ms,
    );
    DiscordInboundOutcome::Interaction {
        event: Box::new(InboundEvent {
            event_uid,
            platform: PlatformId::Discord,
            platform_event_id: interaction_id,
            platform_message_id,
            timestamp_ms,
            sender,
            scope,
            thread,
            payload,
            raw_attributes: BTreeMap::new(),
        }),
        immediate_ack_json,
    }
}
