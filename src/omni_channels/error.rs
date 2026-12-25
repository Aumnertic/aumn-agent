use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical platform identifier across the omni-channel gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformId {
    Telegram,
    Slack,
    Discord,
    Matrix,
    Feishu,
    DingTalk,
    WeCom,
    GenericWebhook,
    OneBot,
    PlainText,
}

impl PlatformId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Slack => "slack",
            Self::Discord => "discord",
            Self::Matrix => "matrix",
            Self::Feishu => "feishu",
            Self::DingTalk => "dingtalk",
            Self::WeCom => "wecom",
            Self::GenericWebhook => "generic_webhook",
            Self::OneBot => "onebot",
            Self::PlainText => "plain_text",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug.trim().to_ascii_lowercase().as_str() {
            "telegram" | "tg" => Some(Self::Telegram),
            "slack" => Some(Self::Slack),
            "discord" => Some(Self::Discord),
            "matrix" => Some(Self::Matrix),
            "feishu" | "lark" => Some(Self::Feishu),
            "dingtalk" | "dingding" => Some(Self::DingTalk),
            "wecom" | "wework" | "wxwork" => Some(Self::WeCom),
            "generic_webhook" | "webhook" | "rest" => Some(Self::GenericWebhook),
            "onebot" | "qq" => Some(Self::OneBot),
            "plain_text" | "plaintext" | "text" | "cli" => Some(Self::PlainText),
            _ => None,
        }
    }

    pub fn default_message_char_limit(self) -> usize {
        match self {
            Self::Telegram => 4_096,
            Self::Slack => 3_000,
            Self::Discord => 2_000,
            Self::Matrix => 32_768,
            Self::Feishu => 10_000,
            Self::DingTalk => 5_000,
            Self::WeCom => 2_048,
            Self::GenericWebhook => 16_384,
            Self::OneBot => 4_500,
            Self::PlainText => 8_192,
        }
    }

    pub fn default_stream_edit_interval_ms(self) -> u64 {
        match self {
            Self::Telegram => 1_200,
            Self::Slack => 1_000,
            Self::Discord => 1_250,
            Self::Matrix => 900,
            Self::Feishu => 600,
            Self::DingTalk => 1_000,
            Self::WeCom => 1_500,
            Self::GenericWebhook => 500,
            Self::OneBot => 2_000,
            Self::PlainText => 250,
        }
    }

    pub fn supports_in_place_edit(self) -> bool {
        matches!(
            self,
            Self::Telegram
                | Self::Slack
                | Self::Discord
                | Self::Matrix
                | Self::Feishu
                | Self::GenericWebhook
        )
    }
}

impl fmt::Display for PlatformId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    RateLimited,
    AuthenticationFailed,
    SignatureVerificationFailed,
    ReplayDetected,
    PayloadTooLarge,
    UnsupportedCapability,
    InvalidCardSchema,
    MalformedWirePayload,
    UpstreamHttpError,
    NetworkTransport,
    SessionStateInvalid,
    IdentityNotPaired,
    MediaStagingError,
    StorageError,
    ConfigurationError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryDirective {
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub fallback_to_plain_text: bool,
    pub split_into_smaller_chunks: bool,
    pub refresh_credentials: bool,
}

impl RecoveryDirective {
    pub const NON_RETRYABLE: Self = Self {
        retryable: false,
        retry_after_ms: None,
        fallback_to_plain_text: false,
        split_into_smaller_chunks: false,
        refresh_credentials: false,
    };

    pub fn retry_after(delay_ms: u64) -> Self {
        Self {
            retryable: true,
            retry_after_ms: Some(delay_ms),
            fallback_to_plain_text: false,
            split_into_smaller_chunks: false,
            refresh_credentials: false,
        }
    }
}

#[derive(Debug, Error)]
pub enum OmniError {
    #[error("[{platform}] rate limited on route '{route}', retry after {retry_after_ms}ms")]
    RateLimited { platform: PlatformId, route: String, retry_after_ms: u64, global: bool },
    #[error("[{platform}] authentication or token failure: {reason}")]
    AuthFailure { platform: PlatformId, reason: String, token_expired: bool },
    #[error("[{platform}] cryptographic webhook signature mismatch: {detail}")]
    SignatureMismatch { platform: PlatformId, detail: String },
    #[error("[{platform}] webhook replay or stale timestamp rejected (skew={skew_seconds}s)")]
    ReplayRejected { platform: PlatformId, skew_seconds: i64, event_id: Option<String> },
    #[error("[{platform}] payload size {actual_bytes}B exceeds limit {limit_bytes}B ({context})")]
    PayloadTooLarge { platform: PlatformId, actual_bytes: usize, limit_bytes: usize, context: String },
    #[error("[{platform}] unsupported capability '{capability}': {detail}")]
    UnsupportedCapability { platform: PlatformId, capability: String, detail: String },
    #[error("invalid universal card schema in '{field}': {reason}")]
    InvalidCardSchema { field: String, reason: String },
    #[error("[{platform}] malformed wire payload: {reason}")]
    MalformedWirePayload { platform: PlatformId, reason: String },
    #[error("[{platform}] upstream API HTTP {status} on '{endpoint}': {body_excerpt}")]
    UpstreamApi {
        platform: PlatformId,
        endpoint: String,
        status: u16,
        error_code: Option<String>,
        body_excerpt: String,
    },
    #[error("[{platform}] network transport error: {reason}")]
    Transport { platform: PlatformId, reason: String },
    #[error("session or callback state error for '{key}': {reason}")]
    SessionState { key: String, reason: String },
    #[error("identity pairing failed: {reason}")]
    IdentityPairing { reason: String },
    #[error("media attachment error for '{attachment_id}': {reason}")]
    MediaStaging { attachment_id: String, reason: String },
    #[error("persistence error: {0}")]
    Storage(String),
    #[error("invalid adapter configuration for [{platform}]: {reason}")]
    Configuration { platform: PlatformId, reason: String },
}

pub type OmniResult<T> = Result<T, OmniError>;

impl OmniError {
    pub fn category(&self) -> ErrorCategory {
        match self {
            Self::RateLimited { .. } => ErrorCategory::RateLimited,
            Self::AuthFailure { .. } => ErrorCategory::AuthenticationFailed,
            Self::SignatureMismatch { .. } => ErrorCategory::SignatureVerificationFailed,
            Self::ReplayRejected { .. } => ErrorCategory::ReplayDetected,
            Self::PayloadTooLarge { .. } => ErrorCategory::PayloadTooLarge,
            Self::UnsupportedCapability { .. } => ErrorCategory::UnsupportedCapability,
            Self::InvalidCardSchema { .. } => ErrorCategory::InvalidCardSchema,
            Self::MalformedWirePayload { .. } => ErrorCategory::MalformedWirePayload,
            Self::UpstreamApi { .. } => ErrorCategory::UpstreamHttpError,
            Self::Transport { .. } => ErrorCategory::NetworkTransport,
            Self::SessionState { .. } => ErrorCategory::SessionStateInvalid,
            Self::IdentityPairing { .. } => ErrorCategory::IdentityNotPaired,
            Self::MediaStaging { .. } => ErrorCategory::MediaStagingError,
            Self::Storage(_) => ErrorCategory::StorageError,
            Self::Configuration { .. } => ErrorCategory::ConfigurationError,
        }
    }

    pub fn platform(&self) -> Option<PlatformId> {
        match self {
            Self::RateLimited { platform, .. }
            | Self::AuthFailure { platform, .. }
            | Self::SignatureMismatch { platform, .. }
            | Self::ReplayRejected { platform, .. }
            | Self::PayloadTooLarge { platform, .. }
            | Self::UnsupportedCapability { platform, .. }
            | Self::MalformedWirePayload { platform, .. }
            | Self::UpstreamApi { platform, .. }
            | Self::Transport { platform, .. }
            | Self::Configuration { platform, .. } => Some(*platform),
            _ => None,
        }
    }

    pub fn recovery_directive(&self) -> RecoveryDirective {
        match self {
            Self::RateLimited { retry_after_ms, .. } => RecoveryDirective::retry_after((*retry_after_ms).max(100)),
            Self::AuthFailure { token_expired, .. } => RecoveryDirective {
                retryable: *token_expired,
                retry_after_ms: if *token_expired { Some(250) } else { None },
                fallback_to_plain_text: false,
                split_into_smaller_chunks: false,
                refresh_credentials: *token_expired,
            },
            Self::PayloadTooLarge { .. } => RecoveryDirective {
                retryable: true,
                retry_after_ms: Some(0),
                fallback_to_plain_text: false,
                split_into_smaller_chunks: true,
                refresh_credentials: false,
            },
            Self::UnsupportedCapability { .. } | Self::InvalidCardSchema { .. } => RecoveryDirective {
                retryable: true,
                retry_after_ms: Some(0),
                fallback_to_plain_text: true,
                split_into_smaller_chunks: false,
                refresh_credentials: false,
            },
            Self::UpstreamApi { status, .. } => match *status {
                429 => RecoveryDirective::retry_after(1_500),
                500..=599 => RecoveryDirective::retry_after(1_000),
                400 => RecoveryDirective {
                    retryable: true,
                    retry_after_ms: Some(0),
                    fallback_to_plain_text: true,
                    split_into_smaller_chunks: false,
                    refresh_credentials: false,
                },
                _ => RecoveryDirective::NON_RETRYABLE,
            },
            Self::Transport { .. } => RecoveryDirective::retry_after(750),
            _ => RecoveryDirective::NON_RETRYABLE,
        }
    }

    pub fn is_retryable(&self) -> bool {
        self.recovery_directive().retryable
    }

    pub fn retry_delay(&self) -> Option<Duration> {
        self.recovery_directive().retry_after_ms.map(Duration::from_millis)
    }

    pub fn parse_retry_after_header(raw: &str) -> Option<u64> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(int_secs) = trimmed.parse::<u64>() {
            return Some(int_secs.saturating_mul(1_000));
        }
        if let Ok(float_secs) = trimmed.parse::<f64>()
            && float_secs.is_finite()
            && float_secs >= 0.0
        {
            return Some((float_secs * 1_000.0).ceil() as u64);
        }
        None
    }

    pub fn sanitize_body_excerpt(body: &str, max_chars: usize) -> String {
        let clean = body.trim();
        if clean.chars().count() <= max_chars {
            return clean.to_string();
        }
        let mut out: String = clean.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}

impl From<rusqlite::Error> for OmniError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<serde_json::Error> for OmniError {
    fn from(err: serde_json::Error) -> Self {
        Self::MalformedWirePayload { platform: PlatformId::PlainText, reason: err.to_string() }
    }
}
