use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::cedar_ast::{PolicySet, PolicyStatement};
use super::cedar_eval::{
    AuthzRequest, AuthzResponse, CedarAuthorizer, DecisionEffect, builtin_agent_baseline_policies,
};
use super::cedar_lexer::PolicyParseError;
use super::cedar_parser::CedarParser;
use super::entity::{AttrValue, EntityError, EntityUid};
use super::hierarchy::{EntityHierarchyStore, EntityNode};
use super::ssrf_guard::SsrfGuard;
use super::{GuardrailError, RiskSeverity, SecurityVerdict};

/// Integrated zero-trust capability gate combining Cedar authorization and SSRF egress protection.
#[derive(Debug, Clone)]
pub struct CapabilityPolicyGate {
    pub policies: PolicySet,
    pub entities: EntityHierarchyStore,
    pub authorizer: CedarAuthorizer,
    pub ssrf_guard: SsrfGuard,
}

/// Summary of a capability check across policy and network boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityCheckOutcome {
    pub verdict: SecurityVerdict,
    pub severity: RiskSeverity,
    pub authz: AuthzResponse,
    pub reasons: Vec<String>,
}

impl Default for CapabilityPolicyGate {
    fn default() -> Self {
        Self::with_baseline()
    }
}

impl CapabilityPolicyGate {
    pub fn with_baseline() -> Self {
        Self {
            policies: builtin_agent_baseline_policies(),
            entities: EntityHierarchyStore::new(),
            authorizer: CedarAuthorizer::default(),
            ssrf_guard: SsrfGuard::default(),
        }
    }

    pub fn load_policy_dsl(&mut self, dsl: &str) -> Result<usize, PolicyParseError> {
        let parsed = CedarParser::parse_policy_set(dsl)?;
        let mut added = 0usize;
        for stmt in parsed.static_policies().cloned() {
            self.policies.add_statement(stmt);
            added += 1;
        }
        for tpl in parsed.templates().cloned() {
            self.policies.add_statement(tpl);
            added += 1;
        }
        Ok(added)
    }

    pub fn add_policy(&mut self, stmt: PolicyStatement) {
        self.policies.add_statement(stmt);
    }

    pub fn register_entity(&mut self, node: EntityNode) -> Result<(), EntityError> {
        self.entities.upsert(node)
    }

    /// Evaluates a generic capability request `(principal, action, resource, context)`.
    pub fn evaluate_request(&self, request: &AuthzRequest) -> CapabilityCheckOutcome {
        let authz = self
            .authorizer
            .is_authorized(request, &self.policies, &self.entities);
        if authz.decision == DecisionEffect::Allow {
            CapabilityCheckOutcome {
                verdict: SecurityVerdict::Allow,
                severity: RiskSeverity::Info,
                reasons: authz.advice.clone(),
                authz,
            }
        } else {
            let mut reasons = authz.advice.clone();
            if reasons.is_empty() {
                reasons.push("denied by default-deny capability policy".to_string());
            }
            let severity = if !authz.matched_forbids.is_empty() {
                RiskSeverity::Critical
            } else {
                RiskSeverity::High
            };
            CapabilityCheckOutcome {
                verdict: SecurityVerdict::Deny,
                severity,
                reasons,
                authz,
            }
        }
    }

    /// Evaluates an outbound HTTP capability request against both `SsrfGuard` and Cedar policies.
    pub fn authorize_http_egress(
        &self,
        principal: EntityUid,
        url: &str,
        mut extra_context: BTreeMap<String, AttrValue>,
    ) -> Result<CapabilityCheckOutcome, GuardrailError> {
        let parsed_url = self.ssrf_guard.validate_url(url)?;
        extra_context.insert("url".to_string(), AttrValue::String(url.to_string()));
        extra_context.insert(
            "host".to_string(),
            AttrValue::String(parsed_url.host.clone()),
        );
        extra_context.insert(
            "port".to_string(),
            AttrValue::Long(i64::from(parsed_url.port)),
        );
        if let Some(ip) = parsed_url.resolved_ip_literal {
            extra_context.insert("target_ip".to_string(), AttrValue::IpAddr(ip));
        }

        let action = EntityUid::from_parts("Action", "http.request")?;
        let resource = EntityUid::from_parts("HttpEndpoint", &parsed_url.host)?;
        let req = AuthzRequest {
            principal,
            action,
            resource,
            context: extra_context,
        };
        Ok(self.evaluate_request(&req))
    }
}
