#![forbid(unsafe_code)]

//! Track 05 — Zero-Trust Security Guardrails (`src/guardrails/`).
//!
//! Provides a layered defense-in-depth security subsystem for autonomous `aumn-agent` sessions:
//! - Cedar-inspired declarative `permit`/`forbid` capability policy DSL & DAG hierarchy evaluator
//! - SSRF private-IP, cloud metadata CIDR, and obfuscated IPv4/IPv6 URL egress protection
//! - POSIX/Bash shell command lexer, AST parser, structural risk analyzer & workspace path confinement
//! - Multi-signal indirect prompt-injection scanner, Unicode/encoding deobfuscator & canary watermarks
//! - CaMeL information-flow taint-propagation lattice, DAG, span tracker & capability sink gate
//! - Real-time DLP secret/PII detectors, reversible `<VAULT_TOKEN:id>` vault & host-scoped hydration
//! - Tamper-evident hash-chained SQLite/JSONL audit ledger with RFC 6962 Merkle proofs
//! - Linux `bwrap` + `seccomp-BPF` + `Landlock` + `rlimit` sandbox synthesizer & dynamic HITL matrix

pub mod audit_event;
pub mod audit_ledger;
pub mod bwrap_profile;
pub mod camel_planner;
pub mod canary_watermark;
pub mod capability_gate;
pub mod cedar_ast;
pub mod cedar_eval;
pub mod cedar_lexer;
pub mod cedar_parser;
pub mod checksum_validators;
pub mod crypto_material;
pub mod dlp_engine;
pub mod dlp_policy;
pub mod entity;
pub mod entropy;
pub mod hierarchy;
pub mod hitl_matrix;
pub mod host_hydration;
pub mod injection_patterns;
pub mod injection_scanner;
pub mod landlock_profile;
pub mod merkle_proof;
pub mod obfuscation_decoder;
pub mod path_guard;
pub mod pii_detectors;
pub mod pipeline;
pub mod risk_budget;
pub mod rlimit_profile;
pub mod sandbox_synthesizer;
pub mod seccomp_profile;
pub mod shell_lexer;
pub mod shell_parser;
pub mod shell_risk;
pub mod sink_gate;
pub mod source_scanners;
pub mod span_taint;
pub mod ssrf_guard;
pub mod taint_graph;
pub mod taint_label;
pub mod token_detectors;
pub mod unicode_smuggling;
pub mod vault_store;

#[cfg(test)]
mod pr1_tests;
#[cfg(test)]
mod pr2_tests;
#[cfg(test)]
mod test_pr3;
#[cfg(test)]
mod test_pr4;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use audit_event::{AuditActor, AuditEvent, AuditEventKind, canonicalize_json_value};
pub use audit_ledger::{
    AuditLedgerError, AuditQueryFilter, JsonlAuditLedger, LedgerVerificationReport,
    SealedAuditRecord, SignedLedgerCheckpoint, SqliteAuditLedger,
};
pub use bwrap_profile::{
    BwrapMountRule, BwrapNamespaceFlags, BwrapProfileError, BwrapSandboxProfile,
};
pub use camel_planner::{
    AgentExecutionMode, CamelCapabilityInterpreter, CamelToolDecision, ProposedToolCall,
    ToolCapabilityManifest,
};
pub use canary_watermark::{
    CanaryLeakAlert, CanaryRecord, CanaryWatermarkRegistry, SpotlightedEnvelope,
};
pub use capability_gate::{CapabilityCheckOutcome, CapabilityPolicyGate};
pub use cedar_ast::{
    ActionConstraint, ConditionClause, ConditionKind, Expr, PolicyAnnotations, PolicyEffect,
    PolicyId, PolicySet, PolicyStatement, PolicyTemplateLink, PrincipalConstraint,
    ResourceConstraint, SlotId, WildcardPattern,
};
pub use cedar_eval::{
    AuthzRequest, AuthzResponse, CedarAuthorizer, DecisionEffect, PolicyEvalDiagnostic,
    builtin_agent_baseline_policies,
};
pub use cedar_lexer::{CedarLexer, PolicyParseError, SourceSpan};
pub use cedar_parser::CedarParser;
pub use checksum_validators::{
    PaymentCardBrand, classify_payment_card, validate_cn_resident_id, validate_iban,
    validate_luhn, validate_us_aba_routing, validate_us_ssn_structure, validate_verhoeff,
};
pub use crypto_material::{CryptoMaterialHit, CryptoMaterialKind, CryptoMaterialScanner};
pub use dlp_engine::{
    AppliedRedaction, DlpPipeline, DlpRedactionOutcome, DlpTelemetryStats,
    DlpTransferBlockedError, StreamingDlpRedactor,
};
pub use dlp_policy::{
    DlpChannelProfile, DlpFindingCategory, DlpPolicyConfig, RawDlpSpan, RedactionStrategy,
};
pub use entity::{AttrValue, EntityError, EntityTypeName, EntityUid, FixedDecimal};
pub use entropy::{CharsetClass, EntropyScanner, HighEntropyHit};
pub use hierarchy::{EntityHierarchyStore, EntityNode};
pub use hitl_matrix::{
    ActionReversibility, BlastRadiusClass, HitlApprovalChallenge, HitlEscalationMatrix,
    HitlEscalationTier, HitlMatrixEvaluation, HitlTicketError, RiskSignalVector,
};
pub use host_hydration::{
    HostScopedHydrator, HydratedOutboundRequest, HydrationError, OutboundHttpTemplate,
};
pub use injection_patterns::{
    InjectionPatternCategory, InjectionPatternHit, InjectionPatternMatcher,
};
pub use injection_scanner::{
    IndirectInjectionScanner, InjectionDisposition, InjectionScanReport,
};
pub use landlock_profile::{
    LandlockAbiVersion, LandlockFsAccess, LandlockPathBeneathRule, LandlockRulesetProfile,
    LandlockTcpPortRule,
};
pub use merkle_proof::{AuditConsistencyProof, AuditInclusionProof, MerkleAuditTree};
pub use obfuscation_decoder::{DecodedLayer, ObfuscationDecoder, ObfuscationEncoding};
pub use path_guard::{FsOperationKind, PathConfinementGuard, PathGuardError};
pub use pii_detectors::{PiiHit, PiiKind, PiiScanner};
pub use pipeline::{
    IngestedExternalPayload, PipelineError, PipelineStatusSummary, PreparedToolExecution,
    ZeroTrustGuardrailPipeline,
};
pub use risk_budget::{
    RecordedRiskSample, RiskEventSource, SessionPosture, SessionRiskBudgetTracker,
    SessionRiskSnapshot,
};
pub use rlimit_profile::{RlimitBound, SandboxResourceQuotas};
pub use sandbox_synthesizer::{
    CompiledSandboxPlan, SandboxExecutionSpec, SandboxProfileSynthesizer, SandboxSynthesisError,
};
pub use seccomp_profile::{
    SeccompAction, SeccompArch, SeccompArgConstraint, SeccompCmpOp, SeccompFilterProfile,
    SeccompSyscallRule, SeccompTier,
};
pub use shell_lexer::{RedirectKind, ShellLexError, ShellLexer, ShellToken, ShellWord};
pub use shell_parser::{
    AndOrChain, CommandListItem, IoRedirection, Pipeline, ShellCommand, ShellParseError,
    ShellParser, ShellProgram, SimpleCommand,
};
pub use shell_risk::{ShellRiskAnalyzer, ShellRiskCategory, ShellRiskFinding, ShellRiskReport};
pub use sink_gate::{
    CamelSinkGate, DeclassificationGrant, ExfiltrationSinkKind, SinkGateDecision,
    SinkInvocationCheck,
};
pub use source_scanners::{
    SourceStructuralFinding, UntrustedSourceKind, UntrustedSourceScanner,
};
pub use span_taint::{TaintedByteSpan, TaintedString};
pub use ssrf_guard::{IpCidr, ParsedTargetUrl, RestrictedCidrRule, SsrfError, SsrfGuard};
pub use taint_graph::{
    DependencyKind, TaintDependencyEdge, TaintPropagationGraph, TrackedValueNode, ValueId,
};
pub use taint_label::{
    ConfidentialityClass, FlowCaveat, ProvenanceOrigin, TaintLabel, TrustLevel,
};
pub use token_detectors::{SecretTokenHit, SecretTokenProvider, StructuredTokenScanner};
pub use unicode_smuggling::{
    UnicodeAnomaly, UnicodeAnomalyKind, UnicodeScanResult, UnicodeSmugglingScanner,
};
pub use vault_store::{
    SessionSecretVault, VaultEntryMetadata, VaultError, VaultHydrationScope,
};

/// Unified severity scale shared across policy, shell, injection, taint, DLP, and audit modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RiskSeverity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

/// High-level enforcement verdict returned by guardrail gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SecurityVerdict {
    Allow,
    RequireApproval,
    Deny,
}

/// Unified error type across the `guardrails` subsystem.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum GuardrailError {
    #[error(transparent)]
    Entity(#[from] EntityError),

    #[error(transparent)]
    PolicyParse(#[from] PolicyParseError),

    #[error(transparent)]
    Ssrf(#[from] SsrfError),

    #[error(transparent)]
    PathGuard(#[from] PathGuardError),

    #[error(transparent)]
    ShellParse(#[from] ShellParseError),

    #[error(transparent)]
    Vault(#[from] VaultError),

    #[error(transparent)]
    Hydration(#[from] HydrationError),

    #[error(transparent)]
    DlpBlocked(#[from] DlpTransferBlockedError),

    #[error(transparent)]
    Sandbox(#[from] SandboxSynthesisError),

    #[error(transparent)]
    HitlTicket(#[from] HitlTicketError),
}

pub type GuardrailResult<T> = Result<T, GuardrailError>;
