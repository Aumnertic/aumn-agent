#![forbid(unsafe_code)]

//! Track 05 — Zero-Trust Security Guardrails (`src/guardrails/`).
//!
//! Provides a layered defense-in-depth security subsystem for autonomous `aumn-agent` sessions:
//! - Cedar-inspired declarative `permit`/`forbid` capability policy DSL & DAG hierarchy evaluator
//! - SSRF private-IP, cloud metadata CIDR, and obfuscated IPv4/IPv6 URL egress protection

pub mod capability_gate;
pub mod cedar_ast;
pub mod cedar_eval;
pub mod cedar_lexer;
pub mod cedar_parser;
pub mod entity;
pub mod hierarchy;
pub mod ssrf_guard;

#[cfg(test)]
mod pr1_tests;

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
pub use entity::{AttrValue, EntityError, EntityTypeName, EntityUid, FixedDecimal};
pub use hierarchy::{EntityHierarchyStore, EntityNode};
pub use ssrf_guard::{IpCidr, ParsedTargetUrl, RestrictedCidrRule, SsrfError, SsrfGuard};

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
}

pub type GuardrailResult<T> = Result<T, GuardrailError>;
