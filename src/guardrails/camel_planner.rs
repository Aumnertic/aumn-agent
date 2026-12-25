use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::cedar_ast::PolicySet;
use super::cedar_eval::{AuthzRequest, CedarAuthorizer, DecisionEffect};
use super::entity::{AttrValue, EntityUid};
use super::hierarchy::EntityHierarchyStore;
use super::sink_gate::{
    CamelSinkGate, DeclassificationGrant, ExfiltrationSinkKind, SinkGateDecision,
    SinkInvocationCheck,
};
use super::taint_graph::{TaintPropagationGraph, ValueId};
use super::taint_label::{ConfidentialityClass, TaintLabel, TrustLevel};
use super::{RiskSeverity, SecurityVerdict};

/// Execution privilege tier inspired by CaMeL's separation of Privileged Planner vs Quarantined Data Reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentExecutionMode {
    /// Full tool-calling agent operating on trusted user instructions and clean variable handles.
    PrivilegedPlanner,
    /// Restricted data-extraction sub-call reading untrusted documents with zero side-effect tool access.
    QuarantinedReader,
}

/// Declarative capability manifest registered for each tool exposed to the LLM runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCapabilityManifest {
    pub tool_name: String,
    pub sink_kind: Option<ExfiltrationSinkKind>,
    pub cedar_action: String,
    /// Parameter names that steer control-plane targets (e.g., `"url"`, `"to"`, `"recipient"`, `"command"`, `"path"`).
    pub control_param_names: BTreeSet<String>,
    /// Parameter names carrying payload bodies (e.g., `"body"`, `"content"`, `"message"`, `"data"`).
    pub payload_param_names: BTreeSet<String>,
    /// Parameter name holding destination network hostname or URL for egress domain verification.
    pub host_param_name: Option<String>,
    /// Whether `QuarantinedReader` mode is allowed to invoke this tool (strictly pure/read-only transforms).
    pub allowed_in_quarantined_mode: bool,
}

impl ToolCapabilityManifest {
    pub fn read_only(tool_name: impl Into<String>, cedar_action: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            sink_kind: None,
            cedar_action: cedar_action.into(),
            control_param_names: BTreeSet::new(),
            payload_param_names: BTreeSet::new(),
            host_param_name: None,
            allowed_in_quarantined_mode: true,
        }
    }

    pub fn sink_tool(
        tool_name: impl Into<String>,
        sink_kind: ExfiltrationSinkKind,
        control_params: &[&str],
        payload_params: &[&str],
        host_param: Option<&str>,
    ) -> Self {
        Self {
            tool_name: tool_name.into(),
            sink_kind: Some(sink_kind),
            cedar_action: sink_kind.as_str().to_string(),
            control_param_names: control_params.iter().map(|s| (*s).to_string()).collect(),
            payload_param_names: payload_params.iter().map(|s| (*s).to_string()).collect(),
            host_param_name: host_param.map(str::to_string),
            allowed_in_quarantined_mode: false,
        }
    }
}

/// Structured tool invocation proposed by the LLM with optional explicit variable references (`$var`) or ambient context derivation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposedToolCall {
    pub principal: EntityUid,
    pub mode: AgentExecutionMode,
    pub tool_name: String,
    pub raw_arguments: serde_json::Value,
    /// Optional per-argument `ValueId` provenance bindings when arguments come from CaMeL capability handles.
    pub argument_provenance: BTreeMap<String, Vec<ValueId>>,
}

/// Combined decision produced by `CamelCapabilityInterpreter` across execution mode, CaMeL taint graph, and Cedar policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CamelToolDecision {
    pub verdict: SecurityVerdict,
    pub severity: RiskSeverity,
    pub tool_name: String,
    pub sink_decision: Option<SinkGateDecision>,
    pub cedar_allowed: bool,
    pub reasons: Vec<String>,
}

/// CaMeL-inspired capability interpreter enforcing separation between quarantined data processing
/// and side-effecting tool execution, bridging `TaintPropagationGraph`, `CamelSinkGate`, and `CedarAuthorizer`.
pub struct CamelCapabilityInterpreter {
    manifests: BTreeMap<String, ToolCapabilityManifest>,
    pub sink_gate: CamelSinkGate,
    pub cedar_authorizer: CedarAuthorizer,
}

impl Default for CamelCapabilityInterpreter {
    fn default() -> Self {
        let mut interp = Self::new(CamelSinkGate::default());
        interp.register_default_agent_tools();
        interp
    }
}

impl CamelCapabilityInterpreter {
    pub fn new(sink_gate: CamelSinkGate) -> Self {
        Self {
            manifests: BTreeMap::new(),
            sink_gate,
            cedar_authorizer: CedarAuthorizer::default(),
        }
    }

    pub fn register_manifest(&mut self, manifest: ToolCapabilityManifest) {
        self.manifests.insert(manifest.tool_name.clone(), manifest);
    }

    pub fn get_manifest(&self, tool_name: &str) -> Option<&ToolCapabilityManifest> {
        self.manifests.get(tool_name)
    }

    /// Registers standard `aumn-agent` tool capability profiles (`bash`, `http_request`, `send_email`, `telegram_send`, `write_file`, `read_file`).
    pub fn register_default_agent_tools(&mut self) {
        self.register_manifest(ToolCapabilityManifest::sink_tool(
            "bash",
            ExfiltrationSinkKind::ShellExecution,
            &["command", "cmd", "script", "cwd"],
            &["stdin", "env"],
            None,
        ));
        self.register_manifest(ToolCapabilityManifest::sink_tool(
            "http_request",
            ExfiltrationSinkKind::ExternalHttpRequest,
            &["url", "method", "endpoint"],
            &["body", "json", "headers", "query"],
            Some("url"),
        ));
        self.register_manifest(ToolCapabilityManifest::sink_tool(
            "send_email",
            ExfiltrationSinkKind::SendEmail,
            &["to", "cc", "bcc", "recipient"],
            &["subject", "body", "attachments"],
            Some("to"),
        ));
        self.register_manifest(ToolCapabilityManifest::sink_tool(
            "telegram_send",
            ExfiltrationSinkKind::PostChatMessage,
            &["chat_id", "channel"],
            &["text", "caption"],
            None,
        ));
        self.register_manifest(ToolCapabilityManifest::sink_tool(
            "write_file",
            ExfiltrationSinkKind::FilesystemWrite,
            &["path", "target_file"],
            &["content", "patch"],
            None,
        ));
        self.register_manifest(ToolCapabilityManifest::read_only("read_file", "fs.read"));
        self.register_manifest(ToolCapabilityManifest::read_only(
            "memory_search",
            "memory.search",
        ));
    }

    /// Evaluates `call` against:
    /// 1. Unknown-tool default-deny manifest lookup,
    /// 2. `QuarantinedReader` side-effect prohibition,
    /// 3. CaMeL taint-flow verification on control & payload arguments (falling back to ambient LLM context taint if unbound),
    /// 4. Cedar capability policy evaluation with taint attributes injected into `context`.
    pub fn validate_tool_call(
        &self,
        call: &ProposedToolCall,
        graph: &mut TaintPropagationGraph,
        policies: &PolicySet,
        entities: &EntityHierarchyStore,
        grant: Option<&DeclassificationGrant>,
        now_ms: i64,
    ) -> CamelToolDecision {
        let Some(manifest) = self.manifests.get(&call.tool_name) else {
            return CamelToolDecision {
                verdict: SecurityVerdict::Deny,
                severity: RiskSeverity::High,
                tool_name: call.tool_name.clone(),
                sink_decision: None,
                cedar_allowed: false,
                reasons: vec![format!(
                    "unregistered tool `{}` denied by zero-trust capability manifest",
                    call.tool_name
                )],
            };
        };

        if call.mode == AgentExecutionMode::QuarantinedReader
            && !manifest.allowed_in_quarantined_mode
        {
            return CamelToolDecision {
                verdict: SecurityVerdict::Deny,
                severity: RiskSeverity::Critical,
                tool_name: call.tool_name.clone(),
                sink_decision: None,
                cedar_allowed: false,
                reasons: vec![format!(
                    "quarantined reader mode is strictly forbidden from invoking side-effecting tool `{}`",
                    call.tool_name
                )],
            };
        }

        let ambient_vid = graph.derive_from_llm_context(format!("ambient:{}", call.tool_name));
        let mut control_vids = Vec::new();
        let mut payload_vids = Vec::new();

        if let Some(obj) = call.raw_arguments.as_object() {
            for key in obj.keys() {
                let bound = call
                    .argument_provenance
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| vec![ambient_vid]);
                if manifest.control_param_names.contains(key) {
                    control_vids.extend(bound);
                } else if manifest.payload_param_names.contains(key) {
                    payload_vids.extend(bound);
                } else {
                    control_vids.extend(bound);
                }
            }
        } else {
            control_vids.push(ambient_vid);
        }

        let mut reasons = Vec::new();
        let mut sink_decision = None;
        let mut taint_verdict = SecurityVerdict::Allow;
        let mut max_severity = RiskSeverity::Info;

        if let Some(sink_kind) = manifest.sink_kind {
            let target_descriptor = build_canonical_target_descriptor(&call.tool_name, &call.raw_arguments);
            let target_host = manifest
                .host_param_name
                .as_deref()
                .and_then(|param| call.raw_arguments.get(param))
                .and_then(|v| v.as_str())
                .and_then(extract_host_from_url_or_address);

            let check = SinkInvocationCheck {
                sink: sink_kind,
                tool_name: call.tool_name.clone(),
                target_descriptor,
                target_host,
                control_arguments: control_vids.clone(),
                payload_arguments: payload_vids.clone(),
            };
            let decision = self.sink_gate.evaluate_sink(graph, &check, grant, now_ms);
            taint_verdict = decision.verdict;
            max_severity = max_severity.max(decision.severity);
            reasons.extend(decision.reasons.iter().cloned());
            sink_decision = Some(decision);
        }

        // Compute aggregate taint to populate Cedar `context` attributes
        let mut agg_label = TaintLabel::system_clean();
        for vid in control_vids.iter().chain(payload_vids.iter()) {
            if let Some(lbl) = graph.label_of(*vid) {
                agg_label = agg_label.join(lbl);
            }
        }

        let action_uid = EntityUid::from_parts("Action", &manifest.cedar_action)
            .unwrap_or_else(|_| EntityUid::from_parts("Action", "tool.invoke").expect("valid UID"));
        let resource_uid = EntityUid::from_parts("Tool", &call.tool_name)
            .expect("Tool entity type is a valid identifier");

        let human_approved = grant.is_some() && taint_verdict == SecurityVerdict::Allow;
        let cedar_req = AuthzRequest::new(call.principal.clone(), action_uid, resource_uid)
            .with_context_attr(
                "untrusted_taint",
                AttrValue::Bool(agg_label.trust <= TrustLevel::UntrustedExternal),
            )
            .with_context_attr(
                "confidential_payload",
                AttrValue::Bool(agg_label.confidentiality >= ConfidentialityClass::Confidential),
            )
            .with_context_attr("human_approved", AttrValue::Bool(human_approved))
            .with_context_attr(
                "injection_score",
                AttrValue::Long(i64::from(agg_label.injection_score)),
            );

        let cedar_resp = self
            .cedar_authorizer
            .is_authorized(&cedar_req, policies, entities);
        let cedar_allowed = cedar_resp.decision == DecisionEffect::Allow;
        if !cedar_allowed {
            if cedar_resp.advice.is_empty() {
                reasons.push(format!(
                    "Cedar capability policy denied `{}` for tool `{}`",
                    manifest.cedar_action, call.tool_name
                ));
            } else {
                reasons.extend(cedar_resp.advice);
            }
            max_severity = max_severity.max(RiskSeverity::High);
        }

        let final_verdict = if !cedar_allowed || taint_verdict == SecurityVerdict::Deny {
            SecurityVerdict::Deny
        } else if taint_verdict == SecurityVerdict::RequireApproval {
            SecurityVerdict::RequireApproval
        } else {
            SecurityVerdict::Allow
        };

        CamelToolDecision {
            verdict: final_verdict,
            severity: max_severity,
            tool_name: call.tool_name.clone(),
            sink_decision,
            cedar_allowed,
            reasons,
        }
    }
}

pub fn build_canonical_target_descriptor(tool_name: &str, args: &serde_json::Value) -> String {
    if let Some(obj) = args.as_object() {
        let mut sorted = BTreeMap::new();
        for (k, v) in obj {
            sorted.insert(k.clone(), v.clone());
        }
        if let Ok(canon) = serde_json::to_string(&sorted) {
            return format!("{tool_name}:{canon}");
        }
    }
    format!("{tool_name}:{args}")
}

fn extract_host_from_url_or_address(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next()?;
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = if let Some(after_bracket) = host_port.strip_prefix('[') {
            after_bracket.split(']').next()?
        } else {
            host_port.split(':').next()?
        };
        if !host.is_empty() {
            return Some(host.to_ascii_lowercase());
        }
    }
    if let Some((_, domain)) = trimmed.rsplit_once('@') {
        let clean: String = domain
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
            .collect();
        if !clean.is_empty() {
            return Some(clean.to_ascii_lowercase());
        }
    }
    None
}
