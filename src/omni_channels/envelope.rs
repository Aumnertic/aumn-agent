use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::card_ast::UniversalCard;
use super::error::{OmniError, OmniResult, PlatformId};
use super::thread_context::ThreadContextIr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderProfile {
    pub platform: PlatformId,
    pub platform_user_id: String,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub tenant_or_workspace_id: Option<String>,
    pub is_bot: bool,
    pub is_admin: bool,
    pub locale: Option<String>,
}

impl SenderProfile {
    pub fn new(platform: PlatformId, platform_user_id: impl Into<String>) -> Self {
        Self {
            platform,
            platform_user_id: platform_user_id.into(),
            username: None,
            display_name: None,
            avatar_url: None,
            tenant_or_workspace_id: None,
            is_bot: false,
            is_admin: false,
            locale: None,
        }
    }

    pub fn canonical_actor_uri(&self) -> String {
        let tenant = self.tenant_or_workspace_id.as_deref().filter(|t| !t.is_empty()).unwrap_or("_");
        format!("{}:{tenant}:{}", self.platform.as_str(), self.platform_user_id)
    }

    pub fn best_label(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.username.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or(&self.platform_user_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    DirectMessage,
    GroupChat,
    PublicChannel,
    PrivateChannel,
    ForumTopic,
    EphemeralInteraction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationScope {
    pub platform: PlatformId,
    pub kind: ScopeKind,
    pub container_id: String,
    pub container_name: Option<String>,
    pub workspace_id: Option<String>,
    pub bot_mentioned: bool,
}

impl ConversationScope {
    pub fn direct(platform: PlatformId, container_id: impl Into<String>) -> Self {
        Self {
            platform,
            kind: ScopeKind::DirectMessage,
            container_id: container_id.into(),
            container_name: None,
            workspace_id: None,
            bot_mentioned: true,
        }
    }

    pub fn channel(platform: PlatformId, kind: ScopeKind, container_id: impl Into<String>) -> Self {
        Self {
            platform,
            kind,
            container_id: container_id.into(),
            container_name: None,
            workspace_id: None,
            bot_mentioned: false,
        }
    }

    pub fn is_direct(&self) -> bool {
        self.kind == ScopeKind::DirectMessage
    }

    pub fn requires_activation_trigger(&self) -> bool {
        !matches!(self.kind, ScopeKind::DirectMessage | ScopeKind::EphemeralInteraction)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionTarget {
    pub user_id: String,
    pub display_text: Option<String>,
    pub is_self_bot: bool,
    pub char_offset: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaModality {
    Image,
    Audio,
    VoiceNote,
    Video,
    Document,
    Archive,
    Sticker,
}

impl MediaModality {
    pub fn from_mime(mime: &str) -> Self {
        let lower = mime.trim().to_ascii_lowercase();
        if lower.starts_with("image/") {
            Self::Image
        } else if lower.starts_with("audio/ogg") || lower.contains("opus") {
            Self::VoiceNote
        } else if lower.starts_with("audio/") {
            Self::Audio
        } else if lower.starts_with("video/") {
            Self::Video
        } else if lower.contains("zip") || lower.contains("tar") || lower.contains("gzip") || lower.contains("7z") {
            Self::Archive
        } else {
            Self::Document
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentDescriptor {
    pub attachment_id: String,
    pub filename: String,
    pub mime_type: String,
    pub modality: MediaModality,
    pub size_bytes: Option<u64>,
    pub source_url: Option<String>,
    pub platform_file_key: Option<String>,
    pub sha256_hex: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub requires_authenticated_fetch: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandInvocation {
    pub command_name: String,
    pub raw_args: String,
    pub parsed_options: BTreeMap<String, Value>,
    pub response_url: Option<String>,
    pub interaction_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardActionCallback {
    pub action_id: String,
    pub card_id: Option<String>,
    pub selected_values: Vec<String>,
    pub state_payload: BTreeMap<String, String>,
    pub signed_token: Option<String>,
    pub source_message_id: Option<String>,
    pub interaction_token: Option<String>,
    pub response_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModalSubmission {
    pub callback_id: String,
    pub fields: BTreeMap<String, Value>,
    pub private_metadata: Option<String>,
    pub source_message_id: Option<String>,
    pub interaction_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionDelta {
    pub target_message_id: String,
    pub emoji: String,
    pub added: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InboundPayload {
    Message {
        text: String,
        raw_markup_text: Option<String>,
        mentions: Vec<MentionTarget>,
        attachments: Vec<AttachmentDescriptor>,
    },
    Command(CommandInvocation),
    CardAction(CardActionCallback),
    ModalSubmit(ModalSubmission),
    Reaction(ReactionDelta),
    Lifecycle { event_name: String, details: BTreeMap<String, Value> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboundEvent {
    pub event_uid: String,
    pub platform: PlatformId,
    pub platform_event_id: String,
    pub platform_message_id: Option<String>,
    pub timestamp_ms: i64,
    pub sender: SenderProfile,
    pub scope: ConversationScope,
    pub thread: ThreadContextIr,
    pub payload: InboundPayload,
    pub raw_attributes: BTreeMap<String, Value>,
}

impl InboundEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn text_message(
        platform: PlatformId,
        platform_event_id: impl Into<String>,
        platform_message_id: Option<String>,
        timestamp_ms: i64,
        sender: SenderProfile,
        scope: ConversationScope,
        thread: ThreadContextIr,
        text: impl Into<String>,
    ) -> Self {
        let platform_event_id = platform_event_id.into();
        let event_uid = Self::compute_dedup_fingerprint(
            platform,
            &platform_event_id,
            &sender.platform_user_id,
            timestamp_ms,
        );
        Self {
            event_uid,
            platform,
            platform_event_id,
            platform_message_id,
            timestamp_ms,
            sender,
            scope,
            thread,
            payload: InboundPayload::Message {
                text: text.into(),
                raw_markup_text: None,
                mentions: Vec::new(),
                attachments: Vec::new(),
            },
            raw_attributes: BTreeMap::new(),
        }
    }

    pub fn compute_dedup_fingerprint(
        platform: PlatformId,
        platform_event_id: &str,
        sender_id: &str,
        timestamp_ms: i64,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"omni-inbound-v1:");
        hasher.update(platform.as_str().as_bytes());
        hasher.update(b":");
        if !platform_event_id.trim().is_empty() {
            hasher.update(platform_event_id.trim().as_bytes());
        } else {
            hasher.update(sender_id.as_bytes());
            hasher.update(b":");
            hasher.update(timestamp_ms.to_be_bytes());
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(32);
        for byte in &digest[..16] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    pub fn plain_text(&self) -> Option<&str> {
        match &self.payload {
            InboundPayload::Message { text, .. } => Some(text.as_str()),
            InboundPayload::Command(cmd) => Some(cmd.raw_args.as_str()),
            _ => None,
        }
    }

    pub fn validate(&self) -> OmniResult<()> {
        if self.sender.platform_user_id.trim().is_empty() {
            return Err(OmniError::MalformedWirePayload {
                platform: self.platform,
                reason: "sender.platform_user_id must not be empty".into(),
            });
        }
        if self.scope.container_id.trim().is_empty() {
            return Err(OmniError::MalformedWirePayload {
                platform: self.platform,
                reason: "scope.container_id must not be empty".into(),
            });
        }
        if self.timestamp_ms <= 0 {
            return Err(OmniError::MalformedWirePayload {
                platform: self.platform,
                reason: format!("invalid non-positive timestamp_ms={}", self.timestamp_ms),
            });
        }
        Ok(())
    }

    pub fn reply_target(&self) -> OutboundTarget {
        OutboundTarget {
            platform: self.platform,
            container_id: self.scope.container_id.clone(),
            workspace_id: self.scope.workspace_id.clone(),
            thread: self.thread.for_outbound_reply(self.platform_message_id.as_deref()),
            ephemeral_user_id: (self.scope.kind == ScopeKind::EphemeralInteraction)
                .then(|| self.sender.platform_user_id.clone()),
            interaction_token: match &self.payload {
                InboundPayload::Command(c) => c.interaction_token.clone(),
                InboundPayload::CardAction(a) => a.interaction_token.clone(),
                InboundPayload::ModalSubmit(m) => m.interaction_token.clone(),
                _ => None,
            },
            response_url: match &self.payload {
                InboundPayload::Command(c) => c.response_url.clone(),
                InboundPayload::CardAction(a) => a.response_url.clone(),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundTarget {
    pub platform: PlatformId,
    pub container_id: String,
    pub workspace_id: Option<String>,
    pub thread: ThreadContextIr,
    pub ephemeral_user_id: Option<String>,
    pub interaction_token: Option<String>,
    pub response_url: Option<String>,
}

impl OutboundTarget {
    pub fn direct_channel(platform: PlatformId, container_id: impl Into<String>) -> Self {
        Self {
            platform,
            container_id: container_id.into(),
            workspace_id: None,
            thread: ThreadContextIr::unthreaded(),
            ephemeral_user_id: None,
            interaction_token: None,
            response_url: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundAttachment {
    pub filename: String,
    pub mime_type: String,
    pub caption: Option<String>,
    pub data_base64: Option<String>,
    pub external_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallbackAck {
    pub toast_notice: Option<String>,
    pub is_error: bool,
    pub replacement_card: Option<UniversalCard>,
    pub defer_update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundEditTarget {
    pub platform: PlatformId,
    pub container_id: String,
    pub message_id: String,
    pub interaction_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OutboundAction {
    SendText {
        target: OutboundTarget,
        text: String,
        disable_link_preview: bool,
        silent_notification: bool,
    },
    EditText {
        edit_target: OutboundEditTarget,
        text: String,
        disable_link_preview: bool,
    },
    SendCard {
        target: OutboundTarget,
        card: UniversalCard,
    },
    UpdateCard {
        edit_target: OutboundEditTarget,
        card: UniversalCard,
    },
    SendAttachment {
        target: OutboundTarget,
        attachment: OutboundAttachment,
    },
    DeleteMessage {
        edit_target: OutboundEditTarget,
    },
    AddReaction {
        edit_target: OutboundEditTarget,
        emoji: String,
    },
    SendTypingIndicator {
        target: OutboundTarget,
    },
    AcknowledgeCallback {
        target: OutboundTarget,
        ack: CallbackAck,
    },
}

impl OutboundAction {
    pub fn platform(&self) -> PlatformId {
        match self {
            Self::SendText { target, .. }
            | Self::SendCard { target, .. }
            | Self::SendAttachment { target, .. }
            | Self::SendTypingIndicator { target }
            | Self::AcknowledgeCallback { target, .. } => target.platform,
            Self::EditText { edit_target, .. }
            | Self::UpdateCard { edit_target, .. }
            | Self::DeleteMessage { edit_target }
            | Self::AddReaction { edit_target, .. } => edit_target.platform,
        }
    }

    pub fn container_id(&self) -> &str {
        match self {
            Self::SendText { target, .. }
            | Self::SendCard { target, .. }
            | Self::SendAttachment { target, .. }
            | Self::SendTypingIndicator { target }
            | Self::AcknowledgeCallback { target, .. } => &target.container_id,
            Self::EditText { edit_target, .. }
            | Self::UpdateCard { edit_target, .. }
            | Self::DeleteMessage { edit_target }
            | Self::AddReaction { edit_target, .. } => &edit_target.container_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReceipt {
    pub platform: PlatformId,
    pub container_id: String,
    pub delivered_message_id: Option<String>,
    pub thread_id: Option<String>,
    pub delivered_at_ms: i64,
    pub degraded_to_fallback: bool,
    pub chunk_count: usize,
}

impl DeliveryReceipt {
    pub fn single(
        platform: PlatformId,
        container_id: impl Into<String>,
        message_id: Option<String>,
        delivered_at_ms: i64,
    ) -> Self {
        Self {
            platform,
            container_id: container_id.into(),
            delivered_message_id: message_id,
            thread_id: None,
            delivered_at_ms,
            degraded_to_fallback: false,
            chunk_count: 1,
        }
    }

    pub fn to_edit_target(&self) -> Option<OutboundEditTarget> {
        self.delivered_message_id.as_ref().map(|msg_id| OutboundEditTarget {
            platform: self.platform,
            container_id: self.container_id.clone(),
            message_id: msg_id.clone(),
            interaction_token: None,
        })
    }
}
