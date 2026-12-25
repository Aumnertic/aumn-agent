use std::collections::{BTreeMap, BTreeSet};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use super::audit_event::{canonicalize_json_value, encode_hex};
use super::risk_budget::SessionPosture;
use super::taint_label::{ConfidentialityClass, TrustLevel};
use super::{RiskSeverity, SecurityVerdict};

type HmacSha256 = Hmac<Sha256>;

/// Operational blast radius of an agent action if misdirected or compromised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BlastRadiusClass {
    EphemeralReadOnly = 0,
    WorkspaceLocalReversible = 1,
    PersistentLocalState = 2,
    ExternalThirdPartyEffect = 3,
    SystemOrProductionCritical = 4,
}

/// Degree to which a tool side-effect can be rolled back automatically on failure or regret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ActionReversibility {
    PureNoOp = 0,
    FullyTransactionalUndo = 1,
    ManualCleanupRequired = 2,
    IrreversibleExternalSideEffect = 3,
}

/// Five-level graduated Human-in-the-Loop (HITL) enforcement tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HitlEscalationTier {
    /// Silent automatic execution (`0..=24` composite score, trusted context, nominal session posture).
    Tier0AutoAllow = 0,
    /// Automatic execution paired with asynchronous user/audit notification (`25..=44`).
    Tier1AllowWithAuditNotice = 1,
    /// Pauses execution until 1 authenticated human approves the exact argument-hash ticket (`45..=74`).
    Tier2SingleHumanConfirm = 2,
    /// High-consequence action requiring 2 distinct human approvers (or break-glass cooldown override) (`75..=89`).
    Tier3DualQuorumConfirm = 3,
    /// Immutable hard block (`90..=100`, Cedar `forbid`, quarantined prompt injection, or locked circuit breaker).
    Tier4ImmutableHardBlock = 4,
}

impl HitlEscalationTier {
    pub fn to_security_verdict(self) -> SecurityVerdict {
        match self {
            Self::Tier0AutoAllow | Self::Tier1AllowWithAuditNotice => SecurityVerdict::Allow,
            Self::Tier2SingleHumanConfirm | Self::Tier3DualQuorumConfirm => {
                SecurityVerdict::RequireApproval
            }
            Self::Tier4ImmutableHardBlock => SecurityVerdict::Deny,
        }
    }

    pub fn required_approvers(self) -> usize {
        match self {
            Self::Tier0AutoAllow | Self::Tier1AllowWithAuditNotice => 0,
            Self::Tier2SingleHumanConfirm => 1,
            Self::Tier3DualQuorumConfirm => 2,
            Self::Tier4ImmutableHardBlock => usize::MAX,
        }
    }
}

/// Multi-dimensional security telemetry vector fed into `HitlEscalationMatrix::classify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskSignalVector {
    pub cedar_explicit_forbid: bool,
    pub cedar_permitted: bool,
    pub shell_risk_score: u8,
    pub injection_risk_score: u8,
    pub taint_trust: TrustLevel,
    pub taint_confidentiality: ConfidentialityClass,
    pub dlp_findings_count: usize,
    pub dlp_max_severity: RiskSeverity,
    pub blast_radius: BlastRadiusClass,
    pub reversibility: ActionReversibility,
    pub session_posture: SessionPosture,
}

impl Default for RiskSignalVector {
    fn default() -> Self {
        Self {
            cedar_explicit_forbid: false,
            cedar_permitted: true,
            shell_risk_score: 0,
            injection_risk_score: 0,
            taint_trust: TrustLevel::UserAuthenticated,
            taint_confidentiality: ConfidentialityClass::Public,
            dlp_findings_count: 0,
            dlp_max_severity: RiskSeverity::Info,
            blast_radius: BlastRadiusClass::EphemeralReadOnly,
            reversibility: ActionReversibility::PureNoOp,
            session_posture: SessionPosture::Nominal,
        }
    }
}

/// Structured evaluation output from `HitlEscalationMatrix::classify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitlMatrixEvaluation {
    pub tier: HitlEscalationTier,
    pub verdict: SecurityVerdict,
    pub composite_risk_score: u8,
    pub severity: RiskSeverity,
    pub required_quorum: usize,
    pub rationale: Vec<String>,
}

/// Errors encountered while issuing, voting on, or consuming HITL approval challenges.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HitlTicketError {
    #[error("hard-blocked Tier-4 action cannot issue an approval challenge")]
    CannotApproveHardBlockedAction,

    #[error("unknown or already-consumed HITL challenge `{challenge_id}`")]
    UnknownOrConsumedChallenge { challenge_id: String },

    #[error("HITL challenge `{challenge_id}` expired at {expires_at_ms}ms (now {now_ms}ms)")]
    ChallengeExpired {
        challenge_id: String,
        expires_at_ms: i64,
        now_ms: i64,
    },

    #[error("HMAC signature verification failed on HITL challenge `{challenge_id}`")]
    InvalidChallengeSignature { challenge_id: String },

    #[error("TOCTOU action binding mismatch: approved arguments differ from executed arguments")]
    ActionDigestMismatch,

    #[error("insufficient approval quorum: have {have} of {required} distinct approver(s)")]
    InsufficientQuorum { have: usize, required: usize },

    #[error("challenge explicitly rejected by human reviewer `{reviewer_id}`: {reason}")]
    ExplicitlyRejected { reviewer_id: String, reason: String },
}

/// Cryptographically bound HITL step-up challenge preventing replay and TOCTOU parameter substitution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitlApprovalChallenge {
    pub challenge_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub tier: HitlEscalationTier,
    pub required_quorum: usize,
    pub action_sha256: String,
    pub summary_prompt: String,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub hmac_tag: String,
    pub approved_by: BTreeSet<String>,
    pub rejected_by: Option<(String, String)>,
}

/// Dynamic risk-tiered Human-in-the-Loop (HITL) escalation matrix and quorum ticket manager.
#[derive(Debug, Clone)]
pub struct HitlEscalationMatrix {
    signing_key: Vec<u8>,
    pub default_challenge_ttl_ms: i64,
    pending_challenges: BTreeMap<String, HitlApprovalChallenge>,
    consumed_challenge_ids: BTreeSet<String>,
}

impl Default for HitlEscalationMatrix {
    fn default() -> Self {
        Self::new(b"aumn-hitl-matrix-default-key".to_vec())
    }
}

impl HitlEscalationMatrix {
    pub fn new(signing_key: impl Into<Vec<u8>>) -> Self {
        Self {
            signing_key: signing_key.into(),
            default_challenge_ttl_ms: 10 * 60 * 1_000,
            pending_challenges: BTreeMap::new(),
            consumed_challenge_ids: BTreeSet::new(),
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending_challenges.len()
    }

    /// Maps a `RiskSignalVector` into one of the 5 graduated HITL escalation tiers with full audit rationale.
    pub fn classify(&self, signals: &RiskSignalVector) -> HitlMatrixEvaluation {
        let mut rationale = Vec::new();

        // Hard-block short-circuits
        if signals.cedar_explicit_forbid {
            rationale.push("explicit Cedar `forbid` policy matched".to_string());
        }
        if !signals.cedar_permitted {
            rationale.push("action lacks a matching Cedar `permit` capability".to_string());
        }
        if signals.taint_trust == TrustLevel::AdversarialQuarantined {
            rationale.push("active context is tainted by quarantined adversarial prompt injection".to_string());
        }
        if signals.session_posture == SessionPosture::CircuitBreakerLocked {
            rationale.push("session risk-budget circuit breaker is locked".to_string());
        }
        if signals.shell_risk_score >= 90 {
            rationale.push(format!(
                "critical shell risk score ({}/100) exceeds immutable block ceiling",
                signals.shell_risk_score
            ));
        }

        if !rationale.is_empty() {
            return HitlMatrixEvaluation {
                tier: HitlEscalationTier::Tier4ImmutableHardBlock,
                verdict: SecurityVerdict::Deny,
                composite_risk_score: 100,
                severity: RiskSeverity::Critical,
                required_quorum: usize::MAX,
                rationale,
            };
        }

        let mut score: u16 = 0;

        if signals.shell_risk_score > 0 {
            score += u16::from(signals.shell_risk_score);
            rationale.push(format!("shell risk contribution +{}", signals.shell_risk_score));
        }
        if signals.injection_risk_score > 0 {
            let weighted = (u16::from(signals.injection_risk_score) * 4) / 5;
            score += weighted;
            rationale.push(format!("prompt-injection signal +{weighted}"));
        }

        if signals.taint_trust <= TrustLevel::UntrustedExternal
            && signals.blast_radius >= BlastRadiusClass::WorkspaceLocalReversible
        {
            score += 40;
            rationale.push("untrusted external taint influences side-effecting action (+40)".to_string());
        } else if signals.taint_trust == TrustLevel::SemiTrustedPartner
            && signals.blast_radius >= BlastRadiusClass::ExternalThirdPartyEffect
        {
            score += 20;
            rationale.push("semi-trusted partner taint reaches external effect (+20)".to_string());
        }

        if signals.taint_confidentiality >= ConfidentialityClass::Confidential
            && signals.blast_radius >= BlastRadiusClass::ExternalThirdPartyEffect
        {
            score += 35;
            rationale.push("confidential/secret data crosses external boundary (+35)".to_string());
        }

        let blast_pts: u16 = match signals.blast_radius {
            BlastRadiusClass::EphemeralReadOnly => 0,
            BlastRadiusClass::WorkspaceLocalReversible => 8,
            BlastRadiusClass::PersistentLocalState => 16,
            BlastRadiusClass::ExternalThirdPartyEffect => 28,
            BlastRadiusClass::SystemOrProductionCritical => 45,
        };
        score += blast_pts;

        let rev_pts: u16 = match signals.reversibility {
            ActionReversibility::PureNoOp => 0,
            ActionReversibility::FullyTransactionalUndo => 5,
            ActionReversibility::ManualCleanupRequired => 15,
            ActionReversibility::IrreversibleExternalSideEffect => 25,
        };
        score += rev_pts;

        if signals.dlp_findings_count > 0 {
            let dlp_pts: u16 = match signals.dlp_max_severity {
                RiskSeverity::Critical => 30,
                RiskSeverity::High => 20,
                RiskSeverity::Medium => 10,
                RiskSeverity::Low | RiskSeverity::Info => 5,
            };
            score += dlp_pts;
            rationale.push(format!(
                "{} DLP redaction(s) observed (+{dlp_pts})",
                signals.dlp_findings_count
            ));
        }

        match signals.session_posture {
            SessionPosture::Nominal => {}
            SessionPosture::ElevatedCaution => {
                score += 18;
                rationale.push("session in ElevatedCaution risk posture (+18)".to_string());
            }
            SessionPosture::StrictStepUp => {
                score = score.max(50) + 15;
                rationale.push("session in StrictStepUp risk posture (step-up floor enforced)".to_string());
            }
            SessionPosture::CircuitBreakerLocked => unreachable!("handled above"),
        }

        let clamped = score.min(99) as u8;
        let tier = match clamped {
            0..=24 => HitlEscalationTier::Tier0AutoAllow,
            25..=44 => HitlEscalationTier::Tier1AllowWithAuditNotice,
            45..=74 => HitlEscalationTier::Tier2SingleHumanConfirm,
            75..=99 => HitlEscalationTier::Tier3DualQuorumConfirm,
            _ => HitlEscalationTier::Tier4ImmutableHardBlock,
        };
        let severity = match tier {
            HitlEscalationTier::Tier0AutoAllow => RiskSeverity::Info,
            HitlEscalationTier::Tier1AllowWithAuditNotice => RiskSeverity::Low,
            HitlEscalationTier::Tier2SingleHumanConfirm => RiskSeverity::Medium,
            HitlEscalationTier::Tier3DualQuorumConfirm => RiskSeverity::High,
            HitlEscalationTier::Tier4ImmutableHardBlock => RiskSeverity::Critical,
        };

        HitlMatrixEvaluation {
            tier,
            verdict: tier.to_security_verdict(),
            composite_risk_score: clamped,
            severity,
            required_quorum: tier.required_approvers(),
            rationale,
        }
    }

    /// Creates and registers an HMAC-signed `HitlApprovalChallenge` bound to `(session_id, tool_name, canonical_args)`.
    pub fn issue_challenge(
        &mut self,
        session_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: &serde_json::Value,
        eval: &HitlMatrixEvaluation,
        now_ms: i64,
    ) -> Result<HitlApprovalChallenge, HitlTicketError> {
        if eval.tier == HitlEscalationTier::Tier4ImmutableHardBlock {
            return Err(HitlTicketError::CannotApproveHardBlockedAction);
        }
        let sid = session_id.into();
        let tool = tool_name.into();
        let challenge_id = format!("hitl-{}", Uuid::new_v4());
        let action_sha256 = compute_action_digest(&sid, &tool, arguments);
        let expires_at_ms = now_ms.saturating_add(self.default_challenge_ttl_ms);
        let required_quorum = eval.required_quorum.max(1);

        let hmac_tag = self.compute_challenge_mac(
            &challenge_id,
            &sid,
            &tool,
            required_quorum,
            &action_sha256,
            expires_at_ms,
        );
        let summary_prompt = format!(
            "[{:?} score={}/100 quorum={}] Approve `{}` in session `{}`? Reasons: {}",
            eval.tier,
            eval.composite_risk_score,
            required_quorum,
            tool,
            sid,
            eval.rationale.join("; ")
        );

        let challenge = HitlApprovalChallenge {
            challenge_id: challenge_id.clone(),
            session_id: sid,
            tool_name: tool,
            tier: eval.tier,
            required_quorum,
            action_sha256,
            summary_prompt,
            issued_at_ms: now_ms,
            expires_at_ms,
            hmac_tag,
            approved_by: BTreeSet::new(),
            rejected_by: None,
        };
        self.pending_challenges
            .insert(challenge_id, challenge.clone());
        Ok(challenge)
    }

    /// Records a human reviewer's approval vote (`approver_id`); distinct reviewers are required for Tier-3 quorum.
    pub fn record_approval_vote(
        &mut self,
        challenge_id: &str,
        approver_id: impl Into<String>,
        now_ms: i64,
    ) -> Result<usize, HitlTicketError> {
        let ch = self.pending_challenges.get_mut(challenge_id).ok_or_else(|| {
            HitlTicketError::UnknownOrConsumedChallenge {
                challenge_id: challenge_id.to_string(),
            }
        })?;
        if now_ms > ch.expires_at_ms {
            return Err(HitlTicketError::ChallengeExpired {
                challenge_id: challenge_id.to_string(),
                expires_at_ms: ch.expires_at_ms,
                now_ms,
            });
        }
        if let Some((rev, reason)) = &ch.rejected_by {
            return Err(HitlTicketError::ExplicitlyRejected {
                reviewer_id: rev.clone(),
                reason: reason.clone(),
            });
        }
        ch.approved_by.insert(approver_id.into());
        Ok(ch.approved_by.len())
    }

    pub fn record_rejection(
        &mut self,
        challenge_id: &str,
        reviewer_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Result<(), HitlTicketError> {
        let ch = self.pending_challenges.get_mut(challenge_id).ok_or_else(|| {
            HitlTicketError::UnknownOrConsumedChallenge {
                challenge_id: challenge_id.to_string(),
            }
        })?;
        ch.rejected_by = Some((reviewer_id.into(), reason.into()));
        Ok(())
    }

    /// Atomically verifies quorum, TTL, HMAC integrity, and exact argument digest, then consumes the one-time ticket!
    pub fn verify_and_consume(
        &mut self,
        challenge_id: &str,
        session_id: &str,
        tool_name: &str,
        executed_arguments: &serde_json::Value,
        now_ms: i64,
    ) -> Result<HitlApprovalChallenge, HitlTicketError> {
        if self.consumed_challenge_ids.contains(challenge_id) {
            return Err(HitlTicketError::UnknownOrConsumedChallenge {
                challenge_id: challenge_id.to_string(),
            });
        }
        let ch = self
            .pending_challenges
            .get(challenge_id)
            .cloned()
            .ok_or_else(|| HitlTicketError::UnknownOrConsumedChallenge {
                challenge_id: challenge_id.to_string(),
            })?;

        if now_ms > ch.expires_at_ms {
            self.pending_challenges.remove(challenge_id);
            return Err(HitlTicketError::ChallengeExpired {
                challenge_id: challenge_id.to_string(),
                expires_at_ms: ch.expires_at_ms,
                now_ms,
            });
        }
        if let Some((rev, reason)) = &ch.rejected_by {
            self.pending_challenges.remove(challenge_id);
            return Err(HitlTicketError::ExplicitlyRejected {
                reviewer_id: rev.clone(),
                reason: reason.clone(),
            });
        }

        let expected_mac = self.compute_challenge_mac(
            &ch.challenge_id,
            &ch.session_id,
            &ch.tool_name,
            ch.required_quorum,
            &ch.action_sha256,
            ch.expires_at_ms,
        );
        if ch.hmac_tag != expected_mac {
            return Err(HitlTicketError::InvalidChallengeSignature {
                challenge_id: challenge_id.to_string(),
            });
        }

        let actual_digest = compute_action_digest(session_id, tool_name, executed_arguments);
        if actual_digest != ch.action_sha256 {
            return Err(HitlTicketError::ActionDigestMismatch);
        }

        if ch.approved_by.len() < ch.required_quorum {
            return Err(HitlTicketError::InsufficientQuorum {
                have: ch.approved_by.len(),
                required: ch.required_quorum,
            });
        }

        self.pending_challenges.remove(challenge_id);
        self.consumed_challenge_ids.insert(challenge_id.to_string());
        Ok(ch)
    }

    fn compute_challenge_mac(
        &self,
        challenge_id: &str,
        session_id: &str,
        tool_name: &str,
        quorum: usize,
        action_sha256: &str,
        expires_at_ms: i64,
    ) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.signing_key)
            .expect("HMAC-SHA256 accepts keys of any length");
        mac.update(
            format!(
                "hitl-v1:{challenge_id}:{session_id}:{tool_name}:{quorum}:{action_sha256}:{expires_at_ms}"
            )
            .as_bytes(),
        );
        encode_hex(&mac.finalize().into_bytes())
    }
}

pub fn compute_action_digest(
    session_id: &str,
    tool_name: &str,
    arguments: &serde_json::Value,
) -> String {
    let canon_args = canonicalize_json_value(arguments);
    let mut h = Sha256::new();
    h.update(b"aumn-hitl-action-v1:");
    h.update(session_id.as_bytes());
    h.update(b":");
    h.update(tool_name.as_bytes());
    h.update(b":");
    h.update(canon_args.as_bytes());
    encode_hex(&h.finalize())
}
