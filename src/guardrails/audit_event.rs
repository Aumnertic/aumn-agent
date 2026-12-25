use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{RiskSeverity, SecurityVerdict};

/// Domain event taxonomy recorded inside the tamper-evident security audit ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AuditEventKind {
    CedarPolicyEvaluation,
    ShellCommandRiskAnalysis,
    IndirectInjectionScan,
    CanaryWatermarkAlert,
    CamelTaintSinkCheck,
    DlpPayloadRedaction,
    VaultSecretHydration,
    SandboxProfileSynthesis,
    HitlEscalationChallenge,
    HitlApprovalResolution,
    LedgerCheckpointAnchor,
}

impl AuditEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CedarPolicyEvaluation => "cedar_policy_evaluation",
            Self::ShellCommandRiskAnalysis => "shell_command_risk_analysis",
            Self::IndirectInjectionScan => "indirect_injection_scan",
            Self::CanaryWatermarkAlert => "canary_watermark_alert",
            Self::CamelTaintSinkCheck => "camel_taint_sink_check",
            Self::DlpPayloadRedaction => "dlp_payload_redaction",
            Self::VaultSecretHydration => "vault_secret_hydration",
            Self::SandboxProfileSynthesis => "sandbox_profile_synthesis",
            Self::HitlEscalationChallenge => "hitl_escalation_challenge",
            Self::HitlApprovalResolution => "hitl_approval_resolution",
            Self::LedgerCheckpointAnchor => "ledger_checkpoint_anchor",
        }
    }
}

/// Identity of the agent, subagent, user, or channel correlated with an audit event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditActor {
    pub session_id: String,
    pub principal_uid: String,
    pub channel: Option<String>,
    pub trace_id: Option<String>,
}

impl AuditActor {
    pub fn new(session_id: impl Into<String>, principal_uid: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            principal_uid: principal_uid.into(),
            channel: None,
            trace_id: None,
        }
    }

    pub fn with_channel(mut self, channel: impl Into<String>) -> Self {
        self.channel = Some(channel.into());
        self
    }

    pub fn with_trace_id(mut self, trace_id: impl Into<String>) -> Self {
        self.trace_id = Some(trace_id.into());
        self
    }
}

/// Immutable security audit payload prior to ledger sequence assignment and hash-chain commitment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub event_id: String,
    pub timestamp_ms: i64,
    pub kind: AuditEventKind,
    pub severity: RiskSeverity,
    pub verdict: SecurityVerdict,
    pub actor: AuditActor,
    pub target_resource: String,
    pub summary: String,
    pub attributes: BTreeMap<String, serde_json::Value>,
}

impl AuditEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        event_id: impl Into<String>,
        timestamp_ms: i64,
        kind: AuditEventKind,
        severity: RiskSeverity,
        verdict: SecurityVerdict,
        actor: AuditActor,
        target_resource: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            event_id: event_id.into(),
            timestamp_ms,
            kind,
            severity,
            verdict,
            actor,
            target_resource: target_resource.into(),
            summary: summary.into(),
            attributes: BTreeMap::new(),
        }
    }

    pub fn with_attr(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.attributes.insert(key.into(), value);
        self
    }

    /// Serializes this event into deterministic RFC-8785 JCS-style canonical JSON (lexicographically sorted object keys, no insignificant whitespace).
    pub fn to_canonical_json(&self) -> String {
        let val = serde_json::to_value(self).expect("AuditEvent is always JSON-serializable");
        canonicalize_json_value(&val)
    }

    /// Computes the 32-byte SHA-256 digest of this event's canonical JSON representation.
    pub fn canonical_sha256(&self) -> [u8; 32] {
        let canon = self.to_canonical_json();
        let mut h = Sha256::new();
        h.update(b"aumn-audit-event-v1:");
        h.update(canon.as_bytes());
        let res = h.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&res);
        out
    }

    pub fn canonical_sha256_hex(&self) -> String {
        encode_hex(&self.canonical_sha256())
    }
}

/// Deterministically formats any `serde_json::Value` with lexicographically sorted object keys (UTF-16 / UTF-8 codepoint order)
/// so cryptographic digests remain bit-for-bit reproducible across process restarts and hash-map seeds.
pub fn canonicalize_json_value(value: &serde_json::Value) -> String {
    let mut buf = String::new();
    write_canonical_json(value, &mut buf);
    buf
}

fn write_canonical_json(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(true) => out.push_str("true"),
        serde_json::Value::Bool(false) => out.push_str("false"),
        serde_json::Value::Number(n) => out.push_str(&n.to_string()),
        serde_json::Value::String(s) => {
            out.push_str(&serde_json::to_string(s).expect("JSON string escaping cannot fail"));
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(
                    &serde_json::to_string(k).expect("JSON key string escaping cannot fail"),
                );
                out.push(':');
                write_canonical_json(&map[*k], out);
            }
            out.push('}');
        }
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn decode_hex_32(hex_str: &str) -> Option<[u8; 32]> {
    if hex_str.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let raw = hex_str.as_bytes();
    for i in 0..32 {
        let pair = std::str::from_utf8(&raw[i * 2..i * 2 + 2]).ok()?;
        out[i] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}
