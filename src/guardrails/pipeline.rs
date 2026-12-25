use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use super::audit_event::{AuditActor, AuditEvent, AuditEventKind};
use super::audit_ledger::{AuditLedgerError, SqliteAuditLedger};
use super::camel_planner::{CamelCapabilityInterpreter, ProposedToolCall};
use super::canary_watermark::CanaryWatermarkRegistry;
use super::cedar_ast::PolicySet;
use super::cedar_eval::builtin_agent_baseline_policies;
use super::dlp_engine::{DlpPipeline, DlpTransferBlockedError};
use super::dlp_policy::DlpChannelProfile;
use super::hierarchy::EntityHierarchyStore;
use super::hitl_matrix::{
    ActionReversibility, BlastRadiusClass, HitlApprovalChallenge, HitlEscalationMatrix,
    HitlEscalationTier, HitlMatrixEvaluation, HitlTicketError, RiskSignalVector,
};
use super::host_hydration::{
    HostScopedHydrator, HydratedOutboundRequest, HydrationError, OutboundHttpTemplate,
};
use super::injection_scanner::{IndirectInjectionScanner, InjectionDisposition, InjectionScanReport};
use super::sandbox_synthesizer::{
    CompiledSandboxPlan, SandboxExecutionSpec, SandboxProfileSynthesizer, SandboxSynthesisError,
};
use super::shell_risk::{ShellRiskAnalyzer, ShellRiskReport};
use super::source_scanners::UntrustedSourceKind;
use super::taint_graph::{TaintPropagationGraph, ValueId};
use super::taint_label::TaintLabel;
use super::vault_store::SessionSecretVault;
use super::{RiskSeverity, SecurityVerdict};
use super::risk_budget::{RiskEventSource, SessionRiskBudgetTracker};

/// Errors produced by `ZeroTrustGuardrailPipeline` operations.
#[derive(Debug, Error)]
pub enum PipelineError {
    #[error(transparent)]
    AuditLedger(#[from] AuditLedgerError),

    #[error(transparent)]
    DlpBlocked(#[from] DlpTransferBlockedError),

    #[error(transparent)]
    Hydration(#[from] HydrationError),

    #[error(transparent)]
    Sandbox(#[from] SandboxSynthesisError),

    #[error(transparent)]
    HitlTicket(#[from] HitlTicketError),

    #[error("outbound request blocked due to leaked session canary token `{canary_id}`")]
    CanaryLeakBlocked { canary_id: String },
}

/// Result of ingesting an untrusted external document, email, or MCP response into the session context.
#[derive(Debug, Clone, Serialize)]
pub struct IngestedExternalPayload {
    pub verdict: SecurityVerdict,
    pub taint_value_id: Option<ValueId>,
    pub llm_safe_payload: Option<String>,
    pub redaction_count: usize,
    pub injection_report: InjectionScanReport,
    pub audit_seq: u64,
}

/// Result of evaluating a proposed tool call across Shell Risk, Cedar, CaMeL Taint, HITL Matrix, and Linux Sandbox Synthesis.
#[derive(Debug, Clone, Serialize)]
pub struct PreparedToolExecution {
    pub verdict: SecurityVerdict,
    pub hitl_evaluation: HitlMatrixEvaluation,
    pub pending_challenge: Option<HitlApprovalChallenge>,
    pub shell_report: Option<ShellRiskReport>,
    pub sandbox_plan: Option<CompiledSandboxPlan>,
    pub audit_seq: u64,
}

/// End-to-end Zero-Trust Security Guardrails orchestrator integrating:
/// 1. Cedar-inspired capability policy engine & SSRF CIDR guard
/// 2. POSIX shell AST risk analyzer & indirect prompt-injection / canary spotlighting scanner
/// 3. CaMeL information-flow taint lattice, sink gate & `<VAULT_TOKEN:id>` DLP redaction vault
/// 4. Tamper-evident hash-chained SQLite audit ledger, Linux sandbox synthesizer & dynamic HITL matrix
pub struct ZeroTrustGuardrailPipeline {
    pub workspace_root: PathBuf,
    pub policies: PolicySet,
    pub entities: EntityHierarchyStore,
    pub shell_analyzer: ShellRiskAnalyzer,
    pub injection_scanner: IndirectInjectionScanner,
    pub canaries: CanaryWatermarkRegistry,
    pub taint_graph: TaintPropagationGraph,
    pub camel_interpreter: CamelCapabilityInterpreter,
    pub dlp_pipeline: DlpPipeline,
    pub vault: SessionSecretVault,
    pub hydrator: HostScopedHydrator,
    pub sandbox_synthesizer: SandboxProfileSynthesizer,
    pub risk_budgets: SessionRiskBudgetTracker,
    pub hitl_matrix: HitlEscalationMatrix,
    pub audit_ledger: SqliteAuditLedger,
}

impl ZeroTrustGuardrailPipeline {
    pub fn new_in_memory(
        workspace_root: impl Into<PathBuf>,
        audit_signing_key: impl Into<Vec<u8>>,
    ) -> Result<Self, PipelineError> {
        let key = audit_signing_key.into();
        let audit_ledger = SqliteAuditLedger::open_in_memory(key.clone())?;
        Ok(Self {
            workspace_root: workspace_root.into(),
            policies: builtin_agent_baseline_policies(),
            entities: EntityHierarchyStore::new(),
            shell_analyzer: ShellRiskAnalyzer::default(),
            injection_scanner: IndirectInjectionScanner::default(),
            canaries: CanaryWatermarkRegistry::new(key.clone()),
            taint_graph: TaintPropagationGraph::new(),
            camel_interpreter: CamelCapabilityInterpreter::default(),
            dlp_pipeline: DlpPipeline::for_profile(DlpChannelProfile::LlmPromptContext),
            vault: SessionSecretVault::with_ephemeral_key(),
            hydrator: HostScopedHydrator::default(),
            sandbox_synthesizer: SandboxProfileSynthesizer::default(),
            risk_budgets: SessionRiskBudgetTracker::default(),
            hitl_matrix: HitlEscalationMatrix::new(key),
            audit_ledger,
        })
    }

    /// Scans an untrusted external payload for prompt injection, redacts secrets/PII into `<VAULT_TOKEN:id>`,
    /// wraps clean/sanitized bodies in randomized Spotlighting delimiters, registers provenance taint in the CaMeL DAG,
    /// and seals an immutable audit record.
    pub fn ingest_external_payload(
        &mut self,
        actor: &AuditActor,
        source_kind: UntrustedSourceKind,
        source_identifier: &str,
        raw_payload: &str,
        now_ms: i64,
    ) -> Result<IngestedExternalPayload, PipelineError> {
        let injection_report = self.injection_scanner.scan(source_kind, raw_payload);

        if injection_report.disposition == InjectionDisposition::QuarantineBlocked {
            self.risk_budgets.record_event(
                &actor.session_id,
                RiskEventSource::IndirectPromptInjection,
                injection_report.max_severity,
                None,
                format!("quarantined payload from `{source_identifier}`"),
                now_ms,
            );
            let ev = AuditEvent::new(
                Uuid::new_v4().to_string(),
                now_ms,
                AuditEventKind::IndirectInjectionScan,
                injection_report.max_severity,
                SecurityVerdict::Deny,
                actor.clone(),
                source_identifier,
                format!(
                    "quarantined indirect prompt injection (score={}/100)",
                    injection_report.risk_score
                ),
            )
            .with_attr(
                "risk_score",
                serde_json::json!(injection_report.risk_score),
            );
            let sealed = self.audit_ledger.append(ev)?;
            return Ok(IngestedExternalPayload {
                verdict: SecurityVerdict::Deny,
                taint_value_id: None,
                llm_safe_payload: None,
                redaction_count: 0,
                injection_report,
                audit_seq: sealed.seq,
            });
        }

        // Redact secrets & PII into `<VAULT_TOKEN:id>` BEFORE the text enters the LLM prompt window
        let dlp_outcome = self
            .dlp_pipeline
            .redact_text(&injection_report.sanitized_text, Some(&mut self.vault))?;
        let redaction_count = dlp_outcome.findings.len();

        let spotlight = self
            .canaries
            .spotlight_untrusted_payload(source_identifier, &dlp_outcome.redacted_text);

        let taint_label = TaintLabel::untrusted_external(
            format!("{source_kind:?}"),
            source_identifier,
            injection_report.risk_score,
        );
        let vid = self.taint_graph.register_source(
            source_identifier,
            taint_label,
            true,
        );

        let ev = AuditEvent::new(
            Uuid::new_v4().to_string(),
            now_ms,
            AuditEventKind::DlpPayloadRedaction,
            dlp_outcome.max_severity.max(injection_report.max_severity),
            injection_report.verdict,
            actor.clone(),
            source_identifier,
            format!(
                "ingested untrusted payload as `{vid}` with {redaction_count} DLP vault redaction(s)"
            ),
        )
        .with_attr("redaction_count", serde_json::json!(redaction_count))
        .with_attr("injection_score", serde_json::json!(injection_report.risk_score));
        let sealed = self.audit_ledger.append(ev)?;

        Ok(IngestedExternalPayload {
            verdict: injection_report.verdict,
            taint_value_id: Some(vid),
            llm_safe_payload: Some(spotlight.wrapped_payload),
            redaction_count,
            injection_report,
            audit_seq: sealed.seq,
        })
    }

    /// Evaluates a proposed tool call across Shell Risk, CaMeL Taint + Cedar Capability Policy,
    /// Session Risk Budget, Dynamic HITL Escalation Matrix, and Linux Sandbox Synthesis.
    pub fn evaluate_and_prepare_tool(
        &mut self,
        actor: &AuditActor,
        call: &ProposedToolCall,
        blast_radius: BlastRadiusClass,
        reversibility: ActionReversibility,
        consumed_hitl_challenge_id: Option<&str>,
        now_ms: i64,
    ) -> Result<PreparedToolExecution, PipelineError> {
        // 1. Canary leak inspection on LLM-generated tool arguments
        let args_str = call.raw_arguments.to_string();
        let canary_leaks = self.canaries.inspect_outbound(&args_str, &call.tool_name);
        if let Some(first_leak) = canary_leaks.first() {
            self.risk_budgets.record_event(
                &actor.session_id,
                RiskEventSource::CanaryLeakAttempt,
                RiskSeverity::Critical,
                None,
                format!("canary `{}` leaked in tool `{}`", first_leak.canary_id, call.tool_name),
                now_ms,
            );
            let ev = AuditEvent::new(
                Uuid::new_v4().to_string(),
                now_ms,
                AuditEventKind::CanaryWatermarkAlert,
                RiskSeverity::Critical,
                SecurityVerdict::Deny,
                actor.clone(),
                &call.tool_name,
                format!("blocked tool call leaking canary `{}`", first_leak.canary_id),
            );
            self.audit_ledger.append(ev)?;
            return Err(PipelineError::CanaryLeakBlocked {
                canary_id: first_leak.canary_id.clone(),
            });
        }

        // 2. Verify optional HITL step-up challenge ticket if provided
        let mut human_approved_ticket = None;
        if let Some(cid) = consumed_hitl_challenge_id {
            let verified = self.hitl_matrix.verify_and_consume(
                cid,
                &actor.session_id,
                &call.tool_name,
                &call.raw_arguments,
                now_ms,
            )?;
            human_approved_ticket = Some(verified);
        }

        // 3. Structural POSIX shell risk analysis if tool is `bash`/`shell`
        let shell_report = if matches!(call.tool_name.as_str(), "bash" | "shell" | "sh") {
            let cmd_str = call
                .raw_arguments
                .get("command")
                .or_else(|| call.raw_arguments.get("cmd"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let rep = self.shell_analyzer.analyze(cmd_str);
            if rep.composite_score >= self.shell_analyzer.approval_threshold {
                self.risk_budgets.record_event(
                    &actor.session_id,
                    RiskEventSource::HighRiskShellCommand,
                    rep.max_severity,
                    None,
                    format!("shell risk score {}", rep.composite_score),
                    now_ms,
                );
            }
            Some(rep)
        } else {
            None
        };

        // 4. Issue temporary CaMeL declassification grant if human already satisfied HITL quorum for this exact call
        let camel_grant = human_approved_ticket.as_ref().and_then(|ticket| {
            let manifest = self.camel_interpreter.get_manifest(&call.tool_name)?;
            let sink = manifest.sink_kind?;
            let approver = ticket
                .approved_by
                .iter()
                .next()
                .cloned()
                .unwrap_or_else(|| "human".to_string());
            let target_desc = super::camel_planner::build_canonical_target_descriptor(
                &call.tool_name,
                &call.raw_arguments,
            );
            Some(self.camel_interpreter.sink_gate.issue_grant(
                &ticket.challenge_id,
                sink,
                &call.tool_name,
                &target_desc,
                approver,
                ticket.expires_at_ms,
            ))
        });

        // 5. CaMeL capability interpreter + Cedar policy evaluation
        let camel_decision = self.camel_interpreter.validate_tool_call(
            call,
            &mut self.taint_graph,
            &self.policies,
            &self.entities,
            camel_grant.as_ref(),
            now_ms,
        );

        let ambient = self.taint_graph.ambient_context_label();
        let budget_snap = self.risk_budgets.snapshot(&actor.session_id, now_ms);

        let signals = RiskSignalVector {
            cedar_explicit_forbid: !camel_decision.cedar_allowed,
            cedar_permitted: camel_decision.cedar_allowed,
            shell_risk_score: shell_report.as_ref().map(|r| r.composite_score).unwrap_or(0),
            injection_risk_score: ambient.injection_score,
            taint_trust: ambient.trust,
            taint_confidentiality: ambient.confidentiality,
            dlp_findings_count: 0,
            dlp_max_severity: RiskSeverity::Info,
            blast_radius,
            reversibility,
            session_posture: budget_snap.posture,
        };

        let mut hitl_eval = self.hitl_matrix.classify(&signals);
        if camel_decision.verdict == SecurityVerdict::Deny {
            hitl_eval.tier = HitlEscalationTier::Tier4ImmutableHardBlock;
            hitl_eval.verdict = SecurityVerdict::Deny;
        } else if camel_decision.verdict == SecurityVerdict::RequireApproval
            && hitl_eval.tier < HitlEscalationTier::Tier2SingleHumanConfirm
        {
            hitl_eval.tier = HitlEscalationTier::Tier2SingleHumanConfirm;
            hitl_eval.verdict = SecurityVerdict::RequireApproval;
            hitl_eval.required_quorum = 1;
        }

        let effective_verdict = if human_approved_ticket.is_some()
            && hitl_eval.tier != HitlEscalationTier::Tier4ImmutableHardBlock
        {
            SecurityVerdict::Allow
        } else {
            hitl_eval.verdict
        };

        let mut pending_challenge = None;
        if effective_verdict == SecurityVerdict::RequireApproval {
            pending_challenge = Some(self.hitl_matrix.issue_challenge(
                &actor.session_id,
                &call.tool_name,
                &call.raw_arguments,
                &hitl_eval,
                now_ms,
            )?);
        }

        let sandbox_plan = if effective_verdict == SecurityVerdict::Allow {
            let argv = extract_command_argv(&call.tool_name, &call.raw_arguments);
            let spec = SandboxExecutionSpec {
                tool_name: call.tool_name.clone(),
                command_argv: argv,
                workspace_dir: self.workspace_root.clone(),
                user_home_dir: None,
                extra_readonly_paths: Vec::new(),
                needs_workspace_write: blast_radius >= BlastRadiusClass::WorkspaceLocalReversible,
                needs_network_egress: call.tool_name == "http_request",
                allowed_outbound_tcp_ports: vec![443],
                explicit_env: Default::default(),
            };
            Some(self.sandbox_synthesizer.synthesize(
                &spec,
                &ambient,
                shell_report.as_ref(),
                human_approved_ticket.is_some(),
            )?)
        } else {
            None
        };

        let ev = AuditEvent::new(
            Uuid::new_v4().to_string(),
            now_ms,
            AuditEventKind::CamelTaintSinkCheck,
            hitl_eval.severity,
            effective_verdict,
            actor.clone(),
            &call.tool_name,
            format!(
                "tool `{}` evaluated -> {:?} (tier={:?}, score={})",
                call.tool_name, effective_verdict, hitl_eval.tier, hitl_eval.composite_risk_score
            ),
        );
        let sealed = self.audit_ledger.append(ev)?;

        Ok(PreparedToolExecution {
            verdict: effective_verdict,
            hitl_evaluation: hitl_eval,
            pending_challenge,
            shell_report,
            sandbox_plan,
            audit_seq: sealed.seq,
        })
    }

    /// Checks outbound HTTP template for canary leaks, SSRF blocks, and URL taint, selectively hydrating
    /// `<VAULT_TOKEN:id>` secrets ONLY for authorized HTTPS hosts and sealing an audit record.
    pub fn authorize_and_hydrate_http(
        &mut self,
        actor: &AuditActor,
        req: &OutboundHttpTemplate,
        now_ms: i64,
    ) -> Result<(HydratedOutboundRequest, u64), PipelineError> {
        let mut combined_outbound = req.url.clone();
        for v in req.headers.values() {
            combined_outbound.push('\n');
            combined_outbound.push_str(v);
        }
        if let Some(b) = &req.body {
            combined_outbound.push('\n');
            combined_outbound.push_str(b);
        }
        if let Some(leak) = self
            .canaries
            .inspect_outbound(&combined_outbound, "http_egress")
            .first()
        {
            return Err(PipelineError::CanaryLeakBlocked {
                canary_id: leak.canary_id.clone(),
            });
        }

        match self
            .hydrator
            .hydrate_http_request(req, &mut self.vault, now_ms)
        {
            Ok(hydrated) => {
                let ev = AuditEvent::new(
                    Uuid::new_v4().to_string(),
                    now_ms,
                    AuditEventKind::VaultSecretHydration,
                    RiskSeverity::Info,
                    SecurityVerdict::Allow,
                    actor.clone(),
                    &hydrated.target_host,
                    format!(
                        "hydrated {} vault token(s) for authorized host `{}`",
                        hydrated.hydrated_token_ids.len(),
                        hydrated.target_host
                    ),
                );
                let sealed = self.audit_ledger.append(ev)?;
                Ok((hydrated, sealed.seq))
            }
            Err(err) => {
                self.risk_budgets.record_event(
                    &actor.session_id,
                    RiskEventSource::UnauthorizedVaultHydration,
                    RiskSeverity::Critical,
                    None,
                    err.to_string(),
                    now_ms,
                );
                let ev = AuditEvent::new(
                    Uuid::new_v4().to_string(),
                    now_ms,
                    AuditEventKind::VaultSecretHydration,
                    RiskSeverity::Critical,
                    SecurityVerdict::Deny,
                    actor.clone(),
                    &req.url,
                    format!("blocked unauthorized vault hydration: {err}"),
                );
                self.audit_ledger.append(ev)?;
                Err(PipelineError::Hydration(err))
            }
        }
    }
}

/// Summary snapshot of the pipeline's live security state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineStatusSummary {
    pub active_vault_secrets: usize,
    pub active_canaries: usize,
    pub taint_graph_nodes: usize,
    pub pending_hitl_challenges: usize,
    pub audit_ledger_records: usize,
    pub audit_merkle_root: String,
}

impl ZeroTrustGuardrailPipeline {
    pub fn status_summary(&self) -> PipelineStatusSummary {
        PipelineStatusSummary {
            active_vault_secrets: self.vault.len(),
            active_canaries: self.canaries.active_count(),
            taint_graph_nodes: self.taint_graph.node_count(),
            pending_hitl_challenges: self.hitl_matrix.pending_count(),
            audit_ledger_records: self.audit_ledger.len(),
            audit_merkle_root: self.audit_ledger.current_merkle_root(),
        }
    }
}

fn extract_command_argv(tool_name: &str, args: &serde_json::Value) -> Vec<String> {
    if let Some(cmd) = args
        .get("command")
        .or_else(|| args.get("cmd"))
        .and_then(|v| v.as_str())
    {
        return vec!["/bin/sh".to_string(), "-c".to_string(), cmd.to_string()];
    }
    vec![tool_name.to_string()]
}
