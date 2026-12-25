use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::RiskSeverity;

/// Unified DLP detection category spanning structured secrets, cryptographic material, high-entropy keys, and PII.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DlpFindingCategory {
    ApiToken(String),
    CryptographicKey(String),
    HighEntropySecret,
    PersonalData(String),
    SensitiveFieldValue(String),
}

impl DlpFindingCategory {
    pub fn short_tag(&self) -> String {
        match self {
            Self::ApiToken(p) => format!("SECRET_{p}"),
            Self::CryptographicKey(k) => format!("CRYPTO_{k}"),
            Self::HighEntropySecret => "HIGH_ENTROPY_SECRET".to_string(),
            Self::PersonalData(p) => format!("PII_{p}"),
            Self::SensitiveFieldValue(k) => format!("FIELD_{k}"),
        }
    }
}

/// Strategy used to transform a detected secret or PII span before passing data to an LLM, log file, or external channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RedactionStrategy {
    /// Mint a reversible session token `<VAULT_TOKEN:id>` stored in `SessionSecretVault`.
    ReversibleVaultToken,
    /// Partially mask keeping last 4 chars for operator correlation (`****...abcd`).
    PartialMaskTail4,
    /// Deterministic salted SHA-256 fingerprint (`[REDACTED_HASH:1a2b3c4d]`).
    DeterministicDigest,
    /// Static category placeholder (`[REDACTED:PII_EmailAddress]`).
    CategoryPlaceholder,
    /// Reject transfer entirely if any span matches this rule.
    HardBlockTransfer,
}

/// Destination channel profile governing how aggressively secrets vs PII are redacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DlpChannelProfile {
    /// Prompt or tool result entering LLM context: secrets become `<VAULT_TOKEN:id>` so LLM can reference them safely!
    LlmPromptContext,
    /// Telemetry, trace span attributes, or disk logs: irreversible placeholders/digests only.
    TelemetryAndLogs,
    /// Outbound chat reply to end-user: mask secrets and high-severity credentials.
    UserChatReply,
    /// Unauthenticated external webhook: hard-block secrets and redact PII.
    ExternalWebhook,
}

/// Candidate detection span prior to overlap resolution and redaction formatting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawDlpSpan {
    pub start: usize,
    pub end: usize,
    pub category: DlpFindingCategory,
    pub severity: RiskSeverity,
    pub priority: u8,
    pub raw_secret: String,
    pub default_authorized_hosts: Vec<String>,
}

/// Configurable DLP policy determining per-category redaction strategies and allowlisted literals.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DlpPolicyConfig {
    pub profile: DlpChannelProfile,
    pub secret_strategy: RedactionStrategy,
    pub pii_strategy: RedactionStrategy,
    pub enable_entropy_scanner: bool,
    pub enable_pii_scanner: bool,
    pub allowlisted_literals: BTreeSet<String>,
    pub hash_salt: String,
}

impl DlpPolicyConfig {
    pub fn for_profile(profile: DlpChannelProfile) -> Self {
        let (secret_strategy, pii_strategy) = match profile {
            DlpChannelProfile::LlmPromptContext => (
                RedactionStrategy::ReversibleVaultToken,
                RedactionStrategy::ReversibleVaultToken,
            ),
            DlpChannelProfile::TelemetryAndLogs => (
                RedactionStrategy::DeterministicDigest,
                RedactionStrategy::CategoryPlaceholder,
            ),
            DlpChannelProfile::UserChatReply => (
                RedactionStrategy::PartialMaskTail4,
                RedactionStrategy::PartialMaskTail4,
            ),
            DlpChannelProfile::ExternalWebhook => (
                RedactionStrategy::HardBlockTransfer,
                RedactionStrategy::CategoryPlaceholder,
            ),
        };
        Self {
            profile,
            secret_strategy,
            pii_strategy,
            enable_entropy_scanner: true,
            enable_pii_scanner: true,
            allowlisted_literals: BTreeSet::new(),
            hash_salt: "aumn-dlp-default-salt".to_string(),
        }
    }

    pub fn allowlist_literal(mut self, lit: impl Into<String>) -> Self {
        self.allowlisted_literals.insert(lit.into());
        self
    }

    pub fn strategy_for(&self, category: &DlpFindingCategory) -> RedactionStrategy {
        match category {
            DlpFindingCategory::PersonalData(_) => self.pii_strategy,
            _ => self.secret_strategy,
        }
    }

    /// Formats a non-vault irreversible replacement string for `span`.
    pub fn format_irreversible_replacement(&self, span: &RawDlpSpan, strategy: RedactionStrategy) -> String {
        match strategy {
            RedactionStrategy::PartialMaskTail4 => mask_tail_chars(&span.raw_secret, 4),
            RedactionStrategy::DeterministicDigest => {
                let mut h = Sha256::new();
                h.update(self.hash_salt.as_bytes());
                h.update(b":");
                h.update(span.raw_secret.as_bytes());
                let digest = h.finalize();
                format!(
                    "[REDACTED_HASH:{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}]",
                    digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
                )
            }
            RedactionStrategy::CategoryPlaceholder
            | RedactionStrategy::HardBlockTransfer
            | RedactionStrategy::ReversibleVaultToken => {
                format!("[REDACTED:{}]", span.category.short_tag())
            }
        }
    }
}

/// Resolves overlapping candidate spans into a sorted, strictly non-overlapping sequence,
/// preferring higher `priority` (structured token > crypto block > checksum PII > raw entropy) and longer span length.
pub fn resolve_non_overlapping_spans(mut spans: Vec<RawDlpSpan>) -> Vec<RawDlpSpan> {
    spans.retain(|s| s.start < s.end);
    spans.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| (b.end - b.start).cmp(&(a.end - a.start)))
            .then_with(|| a.start.cmp(&b.start))
    });

    let mut accepted: Vec<RawDlpSpan> = Vec::new();
    for candidate in spans {
        let overlaps = accepted
            .iter()
            .any(|existing| candidate.start < existing.end && existing.start < candidate.end);
        if !overlaps {
            accepted.push(candidate);
        }
    }
    accepted.sort_by_key(|s| s.start);
    accepted
}

fn mask_tail_chars(secret: &str, keep_tail: usize) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= keep_tail + 4 {
        return "********".to_string();
    }
    let tail: String = chars[chars.len() - keep_tail..].iter().collect();
    format!("********{tail}")
}
