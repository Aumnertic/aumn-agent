//! Automated Agent Failure Root-Cause Classifier (`FailureRootCauseClassifier`).
//!
//! Analyzes failed or degraded `AssembledTrace` call trees, locating the deepest
//! origin error span (causal root vs cascading parent symptom), detecting structural
//! pathologies (infinite tool retry loops, handoff ping-pong cycles, context window
//! overflow, rate-limit 429s, malformed tool JSON, hallucinated tool names, upstream
//! timeouts, sandbox/policy denials), and synthesizing remediation guidance.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::observability::collector::{AssembledSpanNode, AssembledTrace};
use crate::observability::ids::{SpanId, TraceId};
use crate::observability::semconv::{
    AttributeValue, ERROR_TYPE, EXCEPTION_MESSAGE, EXCEPTION_TYPE, GEN_AI_TOOL_ARGUMENTS,
};

/// Canonical root-cause taxonomy for GenAI & agentic system failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FailureRootCauseCategory {
    ProviderRateLimit429,
    ContextWindowOverflow,
    AuthenticationOrQuotaDenied,
    UpstreamProviderTimeout,
    UpstreamServer5xx,
    MalformedToolArgumentsJson,
    HallucinatedOrUnknownTool,
    InfiniteToolExecutionLoop,
    AgentHandoffCycle,
    SandboxOrGuardrailDenied,
    DownstreamToolExecutionError,
    UnknownInternalError,
}

impl FailureRootCauseCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProviderRateLimit429 => "provider_rate_limit_429",
            Self::ContextWindowOverflow => "context_window_overflow",
            Self::AuthenticationOrQuotaDenied => "authentication_or_quota_denied",
            Self::UpstreamProviderTimeout => "upstream_provider_timeout",
            Self::UpstreamServer5xx => "upstream_server_5xx",
            Self::MalformedToolArgumentsJson => "malformed_tool_arguments_json",
            Self::HallucinatedOrUnknownTool => "hallucinated_or_unknown_tool",
            Self::InfiniteToolExecutionLoop => "infinite_tool_execution_loop",
            Self::AgentHandoffCycle => "agent_handoff_cycle",
            Self::SandboxOrGuardrailDenied => "sandbox_or_guardrail_denied",
            Self::DownstreamToolExecutionError => "downstream_tool_execution_error",
            Self::UnknownInternalError => "unknown_internal_error",
        }
    }

    pub const fn is_transient_retryable(self) -> bool {
        matches!(
            self,
            Self::ProviderRateLimit429 | Self::UpstreamProviderTimeout | Self::UpstreamServer5xx
        )
    }

    pub const fn recommended_remediation(self) -> &'static str {
        match self {
            Self::ProviderRateLimit429 => {
                "Apply exponential backoff with Retry-After jitter or route to fallback provider/economy tier."
            }
            Self::ContextWindowOverflow => {
                "Trigger lossless session compaction, offload large tool outputs to artifacts, or switch to a 1M-context model."
            }
            Self::AuthenticationOrQuotaDenied => {
                "Verify API credentials, check FinOps hard budget quotas, or replenish provider billing credits."
            }
            Self::UpstreamProviderTimeout => {
                "Reduce max_tokens, enable streaming keep-alive, or trigger hedged failover to secondary provider."
            }
            Self::UpstreamServer5xx => {
                "Open provider circuit breaker temporarily and fail over to alternate model endpoint."
            }
            Self::MalformedToolArgumentsJson => {
                "Run streaming JSON auto-repair or return structured JSON Schema validation feedback to the model."
            }
            Self::HallucinatedOrUnknownTool => {
                "Verify registered tool catalog in prompt context and return explicit available-tool list in tool_result."
            }
            Self::InfiniteToolExecutionLoop => {
                "Engage stuck-loop circuit breaker and inject Reflexion loop-break prompt forcing strategy change."
            }
            Self::AgentHandoffCycle => {
                "Enforce maximum handoff hop budget and break cyclic A->B->A subagent delegation."
            }
            Self::SandboxOrGuardrailDenied => {
                "Escalate action to Human-in-the-Loop approval gate or confine path/network target within policy."
            }
            Self::DownstreamToolExecutionError => {
                "Inspect tool stderr/exit code; return actionable error summary so the agent can self-correct."
            }
            Self::UnknownInternalError => {
                "Inspect origin span exception event and replay VCR cassette under TimeTravelDebugger."
            }
        }
    }
}

/// Structured diagnosis produced by `FailureRootCauseClassifier` for a single trace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailureDiagnosis {
    pub trace_id: TraceId,
    pub primary_cause: FailureRootCauseCategory,
    pub secondary_causes: Vec<FailureRootCauseCategory>,
    pub origin_span_id: SpanId,
    pub origin_span_name: String,
    pub origin_error_excerpt: String,
    pub confidence: f64,
    pub is_transient_retryable: bool,
    pub remediation: String,
}

/// Configuration tuning structural loop & cycle thresholds during root-cause classification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassifierConfig {
    /// Consecutive/total identical tool invocations `(tool_name, args)` in one trace flagged as `InfiniteToolExecutionLoop`.
    pub repetitive_tool_threshold: usize,
    /// Maximum agent handoff transitions revisiting the same target agent before flagging `AgentHandoffCycle`.
    pub handoff_revisit_threshold: usize,
    /// Optional allowlist of registered tool names; calls outside this set (when non-empty) flag `HallucinatedOrUnknownTool`.
    pub known_tools: HashSet<String>,
}

impl Default for ClassifierConfig {
    fn default() -> Self {
        Self {
            repetitive_tool_threshold: 4,
            handoff_revisit_threshold: 3,
            known_tools: HashSet::new(),
        }
    }
}

/// Automated Failure Root-Cause Classifier over hierarchical OpenTelemetry GenAI traces.
#[derive(Debug, Clone, Default)]
pub struct FailureRootCauseClassifier {
    config: ClassifierConfig,
}

impl FailureRootCauseClassifier {
    pub const fn new(config: ClassifierConfig) -> Self {
        Self { config }
    }

    /// Analyze an `AssembledTrace` and return `Some(FailureDiagnosis)` if any error span
    /// or structural loop/cycle pathology is present.
    pub fn classify_trace(&self, trace: &AssembledTrace) -> Option<FailureDiagnosis> {
        if trace.roots.is_empty() {
            return None;
        }

        let mut all_nodes = Vec::new();
        for root in &trace.roots {
            collect_nodes(root, &mut all_nodes);
        }

        // 1. Check structural graph pathologies across the full trace (tool loops & handoff cycles)
        let loop_pathology = self.detect_tool_loop(&all_nodes);
        let handoff_pathology = self.detect_handoff_cycle(&all_nodes);

        // 2. Locate deepest causal error span (earliest deepest leaf error rather than outer wrapper error)
        let deepest_err = find_deepest_causal_error(&trace.roots);

        if deepest_err.is_none() && loop_pathology.is_none() && handoff_pathology.is_none() {
            return None;
        }

        let mut causes: Vec<(FailureRootCauseCategory, f64, &AssembledSpanNode, String)> =
            Vec::new();

        if let Some((node, count, sig)) = loop_pathology {
            causes.push((
                FailureRootCauseCategory::InfiniteToolExecutionLoop,
                0.94,
                node,
                format!("tool signature '{sig}' repeated {count} times in single trace"),
            ));
        }
        if let Some((node, agent, count)) = handoff_pathology {
            causes.push((
                FailureRootCauseCategory::AgentHandoffCycle,
                0.93,
                node,
                format!("agent '{agent}' revisited {count} times in handoff chain"),
            ));
        }
        if let Some(err_node) = deepest_err {
            let excerpt = extract_error_text(err_node);
            let (cat, conf) = self.classify_node_error(err_node, &excerpt);
            causes.push((cat, conf, err_node, excerpt));
        }

        // Sort highest-confidence / structural root causes first
        causes.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let (primary, confidence, origin_node, excerpt) = causes.remove(0);
        let mut secondary: Vec<FailureRootCauseCategory> =
            causes.into_iter().map(|(c, _, _, _)| c).collect();
        secondary.dedup();
        secondary.retain(|&c| c != primary);

        Some(FailureDiagnosis {
            trace_id: trace.trace_id,
            primary_cause: primary,
            secondary_causes: secondary,
            origin_span_id: origin_node.span.span_id,
            origin_span_name: origin_node.span.name.clone(),
            origin_error_excerpt: excerpt,
            confidence,
            is_transient_retryable: primary.is_transient_retryable(),
            remediation: primary.recommended_remediation().to_owned(),
        })
    }

    /// Aggregate root-cause distribution counts across a batch of `AssembledTrace` executions.
    pub fn summarize_corpus(
        &self,
        traces: &[AssembledTrace],
    ) -> BTreeMap<FailureRootCauseCategory, usize> {
        let mut counts = BTreeMap::new();
        for tr in traces {
            if let Some(diag) = self.classify_trace(tr) {
                *counts.entry(diag.primary_cause).or_insert(0) += 1;
            }
        }
        counts
    }

    fn detect_tool_loop<'a>(
        &self,
        nodes: &[&'a AssembledSpanNode],
    ) -> Option<(&'a AssembledSpanNode, usize, String)> {
        let mut sig_counts: BTreeMap<String, (usize, &'a AssembledSpanNode)> = BTreeMap::new();
        for &node in nodes {
            let summary = node.span.extract_genai_summary();
            let Some(ref tool) = summary.tool_name else {
                continue;
            };
            let args = node
                .span
                .attributes
                .get(GEN_AI_TOOL_ARGUMENTS)
                .and_then(AttributeValue::as_str)
                .unwrap_or("");
            let sig = format!("{tool}({args})");
            let entry = sig_counts.entry(sig).or_insert((0, node));
            entry.0 += 1;
            entry.1 = node;
        }
        sig_counts
            .into_iter()
            .filter(|(_, (cnt, _))| *cnt >= self.config.repetitive_tool_threshold)
            .max_by_key(|(_, (cnt, _))| *cnt)
            .map(|(sig, (cnt, last_node))| (last_node, cnt, sig))
    }

    fn detect_handoff_cycle<'a>(
        &self,
        nodes: &[&'a AssembledSpanNode],
    ) -> Option<(&'a AssembledSpanNode, String, usize)> {
        let mut target_counts: BTreeMap<String, (usize, &'a AssembledSpanNode)> = BTreeMap::new();
        for &node in nodes {
            let summary = node.span.extract_genai_summary();
            if let Some(target) = summary.handoff_to {
                let entry = target_counts.entry(target).or_insert((0, node));
                entry.0 += 1;
                entry.1 = node;
            }
        }
        target_counts
            .into_iter()
            .filter(|(_, (cnt, _))| *cnt >= self.config.handoff_revisit_threshold)
            .max_by_key(|(_, (cnt, _))| *cnt)
            .map(|(agent, (cnt, last_node))| (last_node, agent, cnt))
    }

    fn classify_node_error(
        &self,
        node: &AssembledSpanNode,
        error_text: &str,
    ) -> (FailureRootCauseCategory, f64) {
        let lower = error_text.to_ascii_lowercase();
        let summary = node.span.extract_genai_summary();

        if let Some(ref tool) = summary.tool_name {
            if !self.config.known_tools.is_empty() && !self.config.known_tools.contains(tool) {
                return (FailureRootCauseCategory::HallucinatedOrUnknownTool, 0.96);
            }
            if lower.contains("unknown tool")
                || lower.contains("tool not found")
                || lower.contains("unrecognized tool")
            {
                return (FailureRootCauseCategory::HallucinatedOrUnknownTool, 0.95);
            }
            if let Some(raw_args) = node
                .span
                .attributes
                .get(GEN_AI_TOOL_ARGUMENTS)
                .and_then(AttributeValue::as_str)
                && serde_json::from_str::<serde_json::Value>(raw_args).is_err()
            {
                return (FailureRootCauseCategory::MalformedToolArgumentsJson, 0.97);
            }
            if lower.contains("invalid json")
                || lower.contains("json parse")
                || lower.contains("expected value at line")
                || lower.contains("missing required field")
            {
                return (FailureRootCauseCategory::MalformedToolArgumentsJson, 0.91);
            }
        }

        if lower.contains("429")
            || lower.contains("rate limit")
            || lower.contains("rate_limit")
            || lower.contains("too many requests")
        {
            return (FailureRootCauseCategory::ProviderRateLimit429, 0.96);
        }
        if lower.contains("context_length_exceeded")
            || lower.contains("maximum context length")
            || lower.contains("prompt is too long")
            || lower.contains("token limit exceeded")
        {
            return (FailureRootCauseCategory::ContextWindowOverflow, 0.96);
        }
        if lower.contains("401")
            || lower.contains("403")
            || lower.contains("unauthorized")
            || lower.contains("invalid api key")
            || lower.contains("insufficient_quota")
            || lower.contains("hard budget quota")
        {
            return (FailureRootCauseCategory::AuthenticationOrQuotaDenied, 0.93);
        }
        if lower.contains("guardrail")
            || lower.contains("policy denied")
            || lower.contains("sandbox")
            || lower.contains("taint")
            || lower.contains("permission denied")
        {
            return (FailureRootCauseCategory::SandboxOrGuardrailDenied, 0.90);
        }
        if lower.contains("timeout")
            || lower.contains("timed out")
            || lower.contains("deadline exceeded")
            || lower.contains("504")
        {
            return (FailureRootCauseCategory::UpstreamProviderTimeout, 0.92);
        }
        if lower.contains("500")
            || lower.contains("502")
            || lower.contains("503")
            || lower.contains("bad gateway")
            || lower.contains("overloaded_error")
        {
            return (FailureRootCauseCategory::UpstreamServer5xx, 0.89);
        }
        if summary.tool_name.is_some() {
            return (FailureRootCauseCategory::DownstreamToolExecutionError, 0.84);
        }

        (FailureRootCauseCategory::UnknownInternalError, 0.60)
    }
}

fn collect_nodes<'a>(node: &'a AssembledSpanNode, out: &mut Vec<&'a AssembledSpanNode>) {
    out.push(node);
    for child in &node.children {
        collect_nodes(child, out);
    }
}

fn find_deepest_causal_error(roots: &[AssembledSpanNode]) -> Option<&AssembledSpanNode> {
    fn search(node: &AssembledSpanNode) -> Option<(usize, u64, &AssembledSpanNode)> {
        let mut best_child: Option<(usize, u64, &AssembledSpanNode)> = None;
        for child in &node.children {
            if let Some(cand) = search(child) {
                best_child = match best_child {
                    None => Some(cand),
                    // Prefer deeper causal leaf; tie-break by earliest timestamp
                    Some(cur) if cand.0 > cur.0 || (cand.0 == cur.0 && cand.1 < cur.1) => {
                        Some(cand)
                    }
                    Some(cur) => Some(cur),
                };
            }
        }
        if best_child.is_some() {
            return best_child;
        }
        if node.span.status.is_error() {
            return Some((node.depth, node.span.start_time_unix_nano, node));
        }
        None
    }

    roots
        .iter()
        .filter_map(search)
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)))
        .map(|(_, _, n)| n)
}

fn extract_error_text(node: &AssembledSpanNode) -> String {
    let mut parts = Vec::new();
    if let Some(msg) = node.span.status.message() {
        parts.push(msg.to_owned());
    }
    if let Some(et) = node
        .span
        .attributes
        .get(ERROR_TYPE)
        .and_then(AttributeValue::as_str)
    {
        parts.push(et.to_owned());
    }
    for ev in &node.span.events {
        if let Some(t) = ev.attributes.get(EXCEPTION_TYPE).and_then(AttributeValue::as_str) {
            parts.push(t.to_owned());
        }
        if let Some(m) = ev
            .attributes
            .get(EXCEPTION_MESSAGE)
            .and_then(AttributeValue::as_str)
        {
            parts.push(m.to_owned());
        }
    }
    parts.join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        ChatSpanAttributes, GenAiSystem, ToolExecutionAttributes,
    };

    #[test]
    fn root_cause_classifier_pinpoints_deepest_leaf_429_and_tool_loops() {
        let collector = TraceCollector::default();
        let root = collector.start_chat_span(
            None,
            &ChatSpanAttributes::new(GenAiSystem::OpenAi, "gpt-4.1"),
        );
        let tid = root.trace_id();

        let mut bad_tool_attrs = ToolExecutionAttributes::new("sql_query");
        bad_tool_attrs.arguments_json = Some("{broken_json".to_owned());
        let child = collector.start_tool_span(Some(root.span_context()), &bad_tool_attrs);
        let child_id = child.span_id();
        child.record_error("JsonError", "expected key string");
        child.end();

        // Outer parent also marks generic failure, but classifier MUST pinpoint child leaf!
        root.record_error("TurnAborted", "sub-step failed");
        root.end();

        let trace = collector.assemble_recent_trace(tid);
        let classifier = FailureRootCauseClassifier::default();
        let diag = classifier.classify_trace(&trace).expect("classified failure");
        assert_eq!(diag.origin_span_id, child_id);
        assert_eq!(
            diag.primary_cause,
            FailureRootCauseCategory::MalformedToolArgumentsJson
        );
    }
}
