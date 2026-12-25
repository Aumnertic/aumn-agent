use std::collections::BTreeMap;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::taint_graph::{TaintPropagationGraph, ValueId};
use super::taint_label::{ConfidentialityClass, FlowCaveat, ProvenanceOrigin, TaintLabel, TrustLevel};
use super::{RiskSeverity, SecurityVerdict};

type HmacSha256 = Hmac<Sha256>;

/// Privileged tool/action capability sink classes protected by CaMeL information-flow rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ExfiltrationSinkKind {
    ShellExecution,
    ExternalHttpRequest,
    SendEmail,
    PostChatMessage,
    FilesystemWrite,
    DatabaseMutation,
    CalendarModification,
    CredentialVaultAccess,
}

impl ExfiltrationSinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ShellExecution => "shell.exec",
            Self::ExternalHttpRequest => "http.request",
            Self::SendEmail => "email.send",
            Self::PostChatMessage => "chat.post",
            Self::FilesystemWrite => "fs.write",
            Self::DatabaseMutation => "db.mutate",
            Self::CalendarModification => "calendar.modify",
            Self::CredentialVaultAccess => "vault.access",
        }
    }
}

/// Proposed tool invocation submitted to `CamelSinkGate` with tainted control (target/recipient/cmd) and payload values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SinkInvocationCheck {
    pub sink: ExfiltrationSinkKind,
    pub tool_name: String,
    /// Canonical destination/command/recipient string (bound into approval digest to prevent TOCTOU swaps).
    pub target_descriptor: String,
    /// Optional target network hostname for HTTP/Email egress domain checks.
    pub target_host: Option<String>,
    /// Values controlling *where* or *what* command runs (e.g. URL, email `to`, shell command string, file path).
    pub control_arguments: Vec<ValueId>,
    /// Values flowing into the *body* / *payload* of the sink (e.g. POST body, email text, file contents).
    pub payload_arguments: Vec<ValueId>,
}

/// Cryptographically bound human-in-the-loop declassification token authorizing one exact `(sink, tool, target)` action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclassificationGrant {
    pub grant_id: String,
    pub sink: ExfiltrationSinkKind,
    pub tool_name: String,
    pub target_sha256: String,
    pub approver_id: String,
    pub expires_at_ms: i64,
    pub hmac_signature: String,
}

/// Decision returned by `CamelSinkGate::evaluate_sink`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SinkGateDecision {
    pub verdict: SecurityVerdict,
    pub severity: RiskSeverity,
    pub sink: ExfiltrationSinkKind,
    pub control_label: TaintLabel,
    pub payload_label: TaintLabel,
    pub blocking_origins: Vec<ProvenanceOrigin>,
    pub reasons: Vec<String>,
    pub required_approval_digest: Option<String>,
}

/// CaMeL capability & information-flow sink gate preventing untrusted tainted context from driving exfiltration or RCE sinks.
#[derive(Debug, Clone)]
pub struct CamelSinkGate {
    signing_key: Vec<u8>,
    known_internal_hosts: Vec<String>,
    min_control_trust: BTreeMap<ExfiltrationSinkKind, TrustLevel>,
}

impl Default for CamelSinkGate {
    fn default() -> Self {
        Self::new(b"aumn-camel-sink-default-key".to_vec())
    }
}

impl CamelSinkGate {
    pub fn new(signing_key: Vec<u8>) -> Self {
        let mut min_control_trust = BTreeMap::new();
        min_control_trust.insert(ExfiltrationSinkKind::ShellExecution, TrustLevel::UserAuthenticated);
        min_control_trust.insert(
            ExfiltrationSinkKind::ExternalHttpRequest,
            TrustLevel::VerifiedInternal,
        );
        min_control_trust.insert(ExfiltrationSinkKind::SendEmail, TrustLevel::UserAuthenticated);
        min_control_trust.insert(ExfiltrationSinkKind::PostChatMessage, TrustLevel::VerifiedInternal);
        min_control_trust.insert(ExfiltrationSinkKind::FilesystemWrite, TrustLevel::VerifiedInternal);
        min_control_trust.insert(ExfiltrationSinkKind::DatabaseMutation, TrustLevel::VerifiedInternal);
        min_control_trust.insert(
            ExfiltrationSinkKind::CalendarModification,
            TrustLevel::UserAuthenticated,
        );
        min_control_trust.insert(
            ExfiltrationSinkKind::CredentialVaultAccess,
            TrustLevel::UserAuthenticated,
        );

        Self {
            signing_key,
            known_internal_hosts: Vec::new(),
            min_control_trust,
        }
    }

    pub fn with_internal_host(mut self, host: impl Into<String>) -> Self {
        self.known_internal_hosts
            .push(host.into().to_ascii_lowercase());
        self
    }

    /// Issues an HMAC-signed `DeclassificationGrant` cryptographically bound to `(sink, tool_name, target_descriptor)`.
    pub fn issue_grant(
        &self,
        grant_id: impl Into<String>,
        sink: ExfiltrationSinkKind,
        tool_name: impl Into<String>,
        target_descriptor: &str,
        approver_id: impl Into<String>,
        expires_at_ms: i64,
    ) -> DeclassificationGrant {
        let gid = grant_id.into();
        let tool = tool_name.into();
        let approver = approver_id.into();
        let target_sha256 = sha256_hex(target_descriptor.as_bytes());
        let payload = format!(
            "{gid}:{}:{tool}:{target_sha256}:{approver}:{expires_at_ms}",
            sink.as_str()
        );
        let hmac_signature = self.sign_hex(payload.as_bytes());

        DeclassificationGrant {
            grant_id: gid,
            sink,
            tool_name: tool,
            target_sha256,
            approver_id: approver,
            expires_at_ms,
            hmac_signature,
        }
    }

    /// Verifies that `grant` has a valid HMAC signature, has not expired at `now_ms`, and matches the exact sink & target.
    pub fn verify_grant(
        &self,
        grant: &DeclassificationGrant,
        check: &SinkInvocationCheck,
        now_ms: i64,
    ) -> Result<(), &'static str> {
        if now_ms > grant.expires_at_ms {
            return Err("declassification grant has expired");
        }
        if grant.sink != check.sink || grant.tool_name != check.tool_name {
            return Err("declassification grant sink/tool mismatch");
        }
        let actual_target_hash = sha256_hex(check.target_descriptor.as_bytes());
        if !constant_time_eq(grant.target_sha256.as_bytes(), actual_target_hash.as_bytes()) {
            return Err("declassification grant target digest mismatch (TOCTOU parameter swap blocked)");
        }
        let payload = format!(
            "{}:{}:{}:{}:{}:{}",
            grant.grant_id,
            grant.sink.as_str(),
            grant.tool_name,
            grant.target_sha256,
            grant.approver_id,
            grant.expires_at_ms
        );
        let expected_sig = self.sign_hex(payload.as_bytes());
        if !constant_time_eq(grant.hmac_signature.as_bytes(), expected_sig.as_bytes()) {
            return Err("invalid HMAC signature on declassification grant");
        }
        Ok(())
    }

    /// Evaluates a proposed sink invocation against CaMeL control-plane integrity and data-plane confidentiality policies.
    pub fn evaluate_sink(
        &self,
        graph: &TaintPropagationGraph,
        check: &SinkInvocationCheck,
        grant: Option<&DeclassificationGrant>,
        now_ms: i64,
    ) -> SinkGateDecision {
        let mut control_label = TaintLabel::system_clean();
        let mut blocking_origins = Vec::new();
        for &vid in &check.control_arguments {
            if let Some(lbl) = graph.label_of(vid) {
                control_label = control_label.join(lbl);
            }
            for orig in graph.untrusted_lineage_origins(vid) {
                if !blocking_origins.contains(&orig) {
                    blocking_origins.push(orig);
                }
            }
        }

        let mut payload_label = TaintLabel::system_clean();
        for &vid in &check.payload_arguments {
            if let Some(lbl) = graph.label_of(vid) {
                payload_label = payload_label.join(lbl);
            }
            for orig in graph.untrusted_lineage_origins(vid) {
                if !blocking_origins.contains(&orig) {
                    blocking_origins.push(orig);
                }
            }
        }

        let combined = control_label.join(&payload_label);
        let approval_digest = sha256_hex(
            format!(
                "{}:{}:{}",
                check.sink.as_str(),
                check.tool_name,
                check.target_descriptor
            )
            .as_bytes(),
        );

        // AdversarialQuarantined inputs can NEVER invoke privileged sinks even before HITL prompt unless explicitly verified
        if combined.trust == TrustLevel::AdversarialQuarantined && grant.is_none() {
            return SinkGateDecision {
                verdict: SecurityVerdict::Deny,
                severity: RiskSeverity::Critical,
                sink: check.sink,
                control_label,
                payload_label,
                blocking_origins,
                reasons: vec![
                    "quarantined prompt-injection payload is hard-blocked from invoking capability sinks"
                        .to_string(),
                ],
                required_approval_digest: Some(approval_digest),
            };
        }

        let mut reasons = Vec::new();
        let required_trust = self
            .min_control_trust
            .get(&check.sink)
            .copied()
            .unwrap_or(TrustLevel::UserAuthenticated);

        // Rule 1: Control-plane integrity — untrusted external context cannot choose target URL, recipient, file path, or shell command
        if control_label.trust < required_trust {
            reasons.push(format!(
                "sink `{}` control argument has trust `{}` below required `{}`",
                check.sink.as_str(),
                control_label.trust,
                required_trust
            ));
        }

        // Rule 2: Shell execution caveat check
        if check.sink == ExfiltrationSinkKind::ShellExecution
            && combined.caveats.contains(&FlowCaveat::NoShellExecution)
        {
            reasons.push("tainted value carries `NoShellExecution` caveat".to_string());
        }

        // Rule 3: Lethal Trifecta prevention — confidential data + untrusted taint influence + external network/message egress
        let is_external_egress = matches!(
            check.sink,
            ExfiltrationSinkKind::ExternalHttpRequest
                | ExfiltrationSinkKind::SendEmail
                | ExfiltrationSinkKind::PostChatMessage
        ) && !check
            .target_host
            .as_ref()
            .is_some_and(|h| self.is_known_internal_host(h));

        if is_external_egress {
            if let Some(host) = &check.target_host
                && !combined.permits_egress_to_host(host)
            {
                reasons.push(format!(
                    "taint caveats forbid external egress of protected data to host `{host}`"
                ));
            }
            if combined.confidentiality >= ConfidentialityClass::Confidential
                && (combined.is_tainted_untrusted() || graph.ambient_context_label().is_tainted_untrusted())
            {
                reasons.push(
                    "CaMeL lethal-trifecta block: confidential data cannot egress externally while untrusted data taints session context"
                        .to_string(),
                );
            }
        }

        if combined
            .caveats
            .contains(&FlowCaveat::RequireExplicitHumanApproval)
        {
            reasons.push("value caveat explicitly requires human-in-the-loop approval".to_string());
        }

        if reasons.is_empty() {
            return SinkGateDecision {
                verdict: SecurityVerdict::Allow,
                severity: RiskSeverity::Info,
                sink: check.sink,
                control_label,
                payload_label,
                blocking_origins: Vec::new(),
                reasons: Vec::new(),
                required_approval_digest: None,
            };
        }

        // Check if a valid human declassification grant overrides the taint escalation
        if let Some(g) = grant {
            match self.verify_grant(g, check, now_ms) {
                Ok(()) => {
                    return SinkGateDecision {
                        verdict: SecurityVerdict::Allow,
                        severity: RiskSeverity::Low,
                        sink: check.sink,
                        control_label,
                        payload_label,
                        blocking_origins,
                        reasons: vec![format!(
                            "approved via verified human declassification grant `{}` by `{}`",
                            g.grant_id, g.approver_id
                        )],
                        required_approval_digest: None,
                    };
                }
                Err(grant_err) => {
                    reasons.push(format!("declassification grant rejected: {grant_err}"));
                    return SinkGateDecision {
                        verdict: SecurityVerdict::Deny,
                        severity: RiskSeverity::Critical,
                        sink: check.sink,
                        control_label,
                        payload_label,
                        blocking_origins,
                        reasons,
                        required_approval_digest: Some(approval_digest),
                    };
                }
            }
        }

        SinkGateDecision {
            verdict: SecurityVerdict::RequireApproval,
            severity: RiskSeverity::High,
            sink: check.sink,
            control_label,
            payload_label,
            blocking_origins,
            reasons,
            required_approval_digest: Some(approval_digest),
        }
    }

    fn is_known_internal_host(&self, host: &str) -> bool {
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        self.known_internal_hosts.iter().any(|h| h == &lower)
    }

    fn sign_hex(&self, msg: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.signing_key)
            .expect("HMAC-SHA256 accepts arbitrary key length");
        mac.update(msg);
        hex_encode(&mac.finalize().into_bytes())
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
