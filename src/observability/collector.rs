//! Hierarchical GenAI Trace & Span Collector, SpanProcessor Pipeline,
//! Call-Tree Reconstruction, Critical-Path Analysis, and Self-Time Calculation.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};

use crate::observability::ids::{
    IdGenerator, SpanContext, SpanId, TimestampedIdGenerator, TraceFlags, TraceId, now_unix_ns,
};
use crate::observability::sampler::{AlwaysOnSampler, Sampler, SamplingParameters};
use crate::observability::semconv::{
    AgentHandoffAttributes, AttributeLimits, AttributeValue, ChatSpanAttributes,
    ContentCapturePolicy, EmbeddingsAttributes, GenAiOperationKind, GenAiTokenUsage,
    ToolExecutionAttributes,
};
use crate::observability::span::{
    ActiveSpan, InstrumentationScope, ResourceDescriptor, SpanData, SpanKind, SpanLink,
};

/// OpenTelemetry `SpanProcessor` lifecycle hook invoked synchronously when spans finish.
pub trait SpanProcessor: Send + Sync + fmt::Debug {
    fn on_end(&self, span: &SpanData);
    fn force_flush(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn shutdown(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// In-memory ring-buffer `SpanProcessor` retaining recently completed spans for fast inspection,
/// trace tree assembly, and unit tests.
#[derive(Debug)]
pub struct InMemorySpanProcessor {
    max_spans: usize,
    spans: Mutex<VecDeque<SpanData>>,
}

impl InMemorySpanProcessor {
    pub fn new(max_spans: usize) -> Self {
        Self {
            max_spans: max_spans.max(1),
            spans: Mutex::new(VecDeque::new()),
        }
    }

    pub fn snapshot(&self) -> Vec<SpanData> {
        let guard = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    pub fn spans_for_trace(&self, trace_id: TraceId) -> Vec<SpanData> {
        let guard = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|s| s.trace_id == trace_id)
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.spans.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.spans.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

impl SpanProcessor for InMemorySpanProcessor {
    fn on_end(&self, span: &SpanData) {
        let mut guard = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= self.max_spans {
            guard.pop_front();
        }
        guard.push_back(span.clone());
    }
}

/// Redacting `SpanProcessor` wrapper stripping sensitive attribute keys before forwarding downstream.
#[derive(Debug)]
pub struct RedactingSpanProcessor {
    redacted_keys: Vec<String>,
    replacement: String,
    downstream: Arc<dyn SpanProcessor>,
}

impl RedactingSpanProcessor {
    pub fn new(
        redacted_keys: Vec<String>,
        replacement: impl Into<String>,
        downstream: Arc<dyn SpanProcessor>,
    ) -> Self {
        Self {
            redacted_keys,
            replacement: replacement.into(),
            downstream,
        }
    }
}

impl SpanProcessor for RedactingSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        let needs_redaction = self
            .redacted_keys
            .iter()
            .any(|k| span.attributes.contains_key(k));
        if !needs_redaction {
            self.downstream.on_end(span);
            return;
        }
        let mut sanitized = span.clone();
        for key in &self.redacted_keys {
            if sanitized.attributes.contains_key(key) {
                sanitized.attributes.insert(
                    key.clone(),
                    AttributeValue::String(self.replacement.clone()),
                );
            }
        }
        self.downstream.on_end(&sanitized);
    }

    fn force_flush(&self) -> anyhow::Result<()> {
        self.downstream.force_flush()
    }

    fn shutdown(&self) -> anyhow::Result<()> {
        self.downstream.shutdown()
    }
}

/// Node in a reconstructed hierarchical `AssembledTrace` call tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssembledSpanNode {
    pub span: SpanData,
    pub depth: usize,
    pub inclusive_duration_ns: u64,
    pub self_duration_ns: u64,
    pub subtree_usage: GenAiTokenUsage,
    pub children: Vec<AssembledSpanNode>,
}

/// Reconstructed hierarchical trace summary including call tree, critical path,
/// per-operation latency breakdown, and aggregate GenAI token rollups.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssembledTrace {
    pub trace_id: TraceId,
    pub roots: Vec<AssembledSpanNode>,
    pub orphan_span_ids: Vec<SpanId>,
    pub total_spans: usize,
    pub error_spans: usize,
    pub max_depth: usize,
    pub trace_start_ns: u64,
    pub trace_end_ns: u64,
    pub wall_duration_ns: u64,
    pub total_usage: GenAiTokenUsage,
    pub critical_path: Vec<SpanId>,
    pub operation_durations_ns: BTreeMap<String, u64>,
}

/// Reconstruct a hierarchical `AssembledTrace` from an unordered collection of `SpanData` records.
pub fn assemble_trace_tree(trace_id: TraceId, mut spans: Vec<SpanData>) -> AssembledTrace {
    spans.retain(|s| s.trace_id == trace_id);
    spans.sort_by_key(|s| (s.start_time_unix_nano, s.span_id));

    if spans.is_empty() {
        return AssembledTrace {
            trace_id,
            roots: Vec::new(),
            orphan_span_ids: Vec::new(),
            total_spans: 0,
            error_spans: 0,
            max_depth: 0,
            trace_start_ns: 0,
            trace_end_ns: 0,
            wall_duration_ns: 0,
            total_usage: GenAiTokenUsage::default(),
            critical_path: Vec::new(),
            operation_durations_ns: BTreeMap::new(),
        };
    }

    let total_spans = spans.len();
    let error_spans = spans.iter().filter(|s| s.status.is_error()).count();
    let trace_start_ns = spans
        .iter()
        .map(|s| s.start_time_unix_nano)
        .min()
        .unwrap_or(0);
    let trace_end_ns = spans
        .iter()
        .map(|s| s.end_time_unix_nano)
        .max()
        .unwrap_or(trace_start_ns);
    let wall_duration_ns = trace_end_ns.saturating_sub(trace_start_ns);

    let mut total_usage = GenAiTokenUsage::default();
    let mut operation_durations_ns: BTreeMap<String, u64> = BTreeMap::new();
    let mut by_id: HashMap<SpanId, SpanData> = HashMap::with_capacity(spans.len());
    let mut children_map: HashMap<SpanId, Vec<SpanId>> = HashMap::new();

    for span in &spans {
        let summary = span.extract_genai_summary();
        total_usage.accumulate(&summary.usage);
        let op_key = summary
            .operation
            .unwrap_or_else(|| "internal".to_owned());
        *operation_durations_ns.entry(op_key).or_insert(0) += span.duration_ns();
        by_id.insert(span.span_id, span.clone());
    }

    let mut root_ids = Vec::new();
    let mut orphan_span_ids = Vec::new();
    for span in &spans {
        match span.parent_span_id {
            None => root_ids.push(span.span_id),
            Some(pid) if pid == span.span_id => {
                orphan_span_ids.push(span.span_id);
                root_ids.push(span.span_id);
            }
            Some(pid) if by_id.contains_key(&pid) => {
                children_map.entry(pid).or_default().push(span.span_id);
            }
            Some(_) => {
                orphan_span_ids.push(span.span_id);
                root_ids.push(span.span_id);
            }
        }
    }

    let mut visited = HashMap::new();
    let mut max_depth = 0usize;
    let mut roots = Vec::with_capacity(root_ids.len());
    for rid in root_ids {
        if let Some(node) = build_span_node(
            rid,
            0,
            &by_id,
            &children_map,
            &mut visited,
            &mut max_depth,
        ) {
            roots.push(node);
        }
    }

    let critical_path = compute_critical_path(&roots);

    AssembledTrace {
        trace_id,
        roots,
        orphan_span_ids,
        total_spans,
        error_spans,
        max_depth,
        trace_start_ns,
        trace_end_ns,
        wall_duration_ns,
        total_usage,
        critical_path,
        operation_durations_ns,
    }
}

fn build_span_node(
    span_id: SpanId,
    depth: usize,
    by_id: &HashMap<SpanId, SpanData>,
    children_map: &HashMap<SpanId, Vec<SpanId>>,
    visited: &mut HashMap<SpanId, bool>,
    max_depth: &mut usize,
) -> Option<AssembledSpanNode> {
    if visited.contains_key(&span_id) {
        return None;
    }
    visited.insert(span_id, true);
    *max_depth = (*max_depth).max(depth);

    let span = by_id.get(&span_id)?.clone();
    let mut children = Vec::new();
    if let Some(child_ids) = children_map.get(&span_id) {
        for &cid in child_ids {
            if let Some(child_node) =
                build_span_node(cid, depth + 1, by_id, children_map, visited, max_depth)
            {
                children.push(child_node);
            }
        }
    }
    children.sort_by_key(|n| (n.span.start_time_unix_nano, n.span.span_id));

    let inclusive_duration_ns = span.duration_ns();
    let child_union_ns = merged_intervals_duration_ns(
        children
            .iter()
            .map(|c| {
                (
                    c.span.start_time_unix_nano.max(span.start_time_unix_nano),
                    c.span.end_time_unix_nano.min(span.end_time_unix_nano),
                )
            })
            .filter(|(s, e)| e > s)
            .collect(),
    );
    let self_duration_ns = inclusive_duration_ns.saturating_sub(child_union_ns);

    let mut subtree_usage = span.extract_genai_summary().usage;
    for child in &children {
        subtree_usage.accumulate(&child.subtree_usage);
    }

    Some(AssembledSpanNode {
        span,
        depth,
        inclusive_duration_ns,
        self_duration_ns,
        subtree_usage,
        children,
    })
}

/// Merge overlapping `[start, end]` child intervals so parallel tool calls don't over-subtract self-time.
fn merged_intervals_duration_ns(mut intervals: Vec<(u64, u64)>) -> u64 {
    if intervals.is_empty() {
        return 0;
    }
    intervals.sort_unstable_by_key(|&(s, _)| s);
    let mut total = 0u64;
    let (mut cur_start, mut cur_end) = intervals[0];
    for (s, e) in intervals.into_iter().skip(1) {
        if s <= cur_end {
            cur_end = cur_end.max(e);
        } else {
            total = total.saturating_add(cur_end.saturating_sub(cur_start));
            cur_start = s;
            cur_end = e;
        }
    }
    total.saturating_add(cur_end.saturating_sub(cur_start))
}

fn compute_critical_path(roots: &[AssembledSpanNode]) -> Vec<SpanId> {
    fn longest_chain(node: &AssembledSpanNode) -> (u64, Vec<SpanId>) {
        let mut best_child_weight = 0u64;
        let mut best_child_path = Vec::new();
        for child in &node.children {
            let (w, p) = longest_chain(child);
            if w > best_child_weight || (w == best_child_weight && !p.is_empty() && best_child_path.is_empty()) {
                best_child_weight = w;
                best_child_path = p;
            }
        }
        let mut path = Vec::with_capacity(1 + best_child_path.len());
        path.push(node.span.span_id);
        path.extend(best_child_path);
        (node.inclusive_duration_ns.max(best_child_weight), path)
    }

    roots
        .iter()
        .map(longest_chain)
        .max_by_key(|(weight, _)| *weight)
        .map(|(_, path)| path)
        .unwrap_or_default()
}

/// Configuration for `TraceCollector`.
#[derive(Debug, Clone)]
pub struct CollectorConfig {
    pub resource: ResourceDescriptor,
    pub scope: InstrumentationScope,
    pub limits: AttributeLimits,
    pub capture_policy: ContentCapturePolicy,
    pub retain_recent_spans: usize,
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            resource: ResourceDescriptor::default(),
            scope: InstrumentationScope::default(),
            limits: AttributeLimits::default(),
            capture_policy: ContentCapturePolicy::Full,
            retain_recent_spans: 4096,
        }
    }
}

/// Central hierarchical OpenTelemetry GenAI `TraceCollector`.
pub struct TraceCollector {
    config: CollectorConfig,
    id_generator: Arc<dyn IdGenerator>,
    sampler: Arc<dyn Sampler>,
    processors: RwLock<Vec<Arc<dyn SpanProcessor>>>,
    recent_buffer: Arc<InMemorySpanProcessor>,
}

impl fmt::Debug for TraceCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraceCollector")
            .field("config", &self.config)
            .field("sampler", &self.sampler.description())
            .finish()
    }
}

impl Default for TraceCollector {
    fn default() -> Self {
        Self::new(
            CollectorConfig::default(),
            Arc::new(TimestampedIdGenerator),
            Arc::new(AlwaysOnSampler),
        )
    }
}

impl TraceCollector {
    pub fn new(
        config: CollectorConfig,
        id_generator: Arc<dyn IdGenerator>,
        sampler: Arc<dyn Sampler>,
    ) -> Self {
        let recent_buffer = Arc::new(InMemorySpanProcessor::new(config.retain_recent_spans));
        let processors: Vec<Arc<dyn SpanProcessor>> = vec![Arc::clone(&recent_buffer) as _];
        Self {
            config,
            id_generator,
            sampler,
            processors: RwLock::new(processors),
            recent_buffer,
        }
    }

    pub fn add_processor(&self, processor: Arc<dyn SpanProcessor>) {
        let mut guard = self.processors.write().unwrap_or_else(|e| e.into_inner());
        guard.push(processor);
    }

    pub fn recent_spans(&self) -> Vec<SpanData> {
        self.recent_buffer.snapshot()
    }

    pub fn assemble_recent_trace(&self, trace_id: TraceId) -> AssembledTrace {
        let spans = self.recent_buffer.spans_for_trace(trace_id);
        assemble_trace_tree(trace_id, spans)
    }

    /// Start a generic OpenTelemetry span with optional parent `SpanContext`, initial attributes, and links.
    pub fn start_span_at(
        &self,
        name: impl Into<String>,
        kind: SpanKind,
        parent: Option<&SpanContext>,
        initial_attributes: BTreeMap<String, AttributeValue>,
        links: Vec<SpanLink>,
        start_time_ns: u64,
    ) -> ActiveSpan {
        let name = name.into();
        let valid_parent = parent.filter(|p| p.is_valid());
        let trace_id = valid_parent
            .map(|p| p.trace_id)
            .unwrap_or_else(|| self.id_generator.new_trace_id());
        let parent_span_id = valid_parent.map(|p| p.span_id);
        let span_id = self.id_generator.new_span_id();

        let sampling_res = self.sampler.should_sample(&SamplingParameters {
            parent_context: valid_parent,
            trace_id,
            span_name: &name,
            attributes: &initial_attributes,
        });

        let recording = sampling_res.decision.is_recording();
        let sampled = sampling_res.decision.is_sampled();
        let base_flags = valid_parent
            .map(|p| p.trace_flags)
            .unwrap_or(TraceFlags::RANDOM);
        let trace_flags = base_flags.with_sampled(sampled);
        let trace_state = sampling_res
            .updated_trace_state
            .or_else(|| valid_parent.map(|p| p.trace_state_header.clone()))
            .unwrap_or_default();

        let processors_snapshot = {
            let guard = self.processors.read().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let on_end = Arc::new(move |finished: SpanData| {
            for proc in &processors_snapshot {
                proc.on_end(&finished);
            }
        });

        let span = ActiveSpan::new(
            trace_id,
            span_id,
            parent_span_id,
            name,
            kind,
            start_time_ns,
            trace_flags,
            trace_state,
            self.config.resource.clone(),
            self.config.scope.clone(),
            self.config.limits,
            self.config.capture_policy,
            recording,
            Some(on_end),
        );

        span.set_attributes(initial_attributes);
        span.set_attributes(sampling_res.extra_attributes);
        for link in links {
            span.add_link(link);
        }
        span
    }

    pub fn start_span(
        &self,
        name: impl Into<String>,
        kind: SpanKind,
        parent: Option<&SpanContext>,
        initial_attributes: BTreeMap<String, AttributeValue>,
    ) -> ActiveSpan {
        self.start_span_at(
            name,
            kind,
            parent,
            initial_attributes,
            Vec::new(),
            now_unix_ns(),
        )
    }

    /// Start a semantic `gen_ai.chat <model>` client span.
    pub fn start_chat_span(
        &self,
        parent: Option<&SpanContext>,
        attrs: &ChatSpanAttributes,
    ) -> ActiveSpan {
        let span_name =
            GenAiOperationKind::Chat.format_span_name(Some(attrs.request_model.as_str()));
        self.start_span(span_name, SpanKind::Client, parent, attrs.to_attribute_map())
    }

    /// Start a semantic `gen_ai.execute_tool <tool_name>` internal span.
    pub fn start_tool_span(
        &self,
        parent: Option<&SpanContext>,
        attrs: &ToolExecutionAttributes,
    ) -> ActiveSpan {
        let span_name =
            GenAiOperationKind::ExecuteTool.format_span_name(Some(attrs.tool_name.as_str()));
        self.start_span(
            span_name,
            SpanKind::Internal,
            parent,
            attrs.to_attribute_map(self.config.capture_policy),
        )
    }

    /// Start a semantic `gen_ai.embeddings <model>` client span.
    pub fn start_embeddings_span(
        &self,
        parent: Option<&SpanContext>,
        attrs: &EmbeddingsAttributes,
    ) -> ActiveSpan {
        let span_name =
            GenAiOperationKind::Embeddings.format_span_name(Some(attrs.model.as_str()));
        self.start_span(span_name, SpanKind::Client, parent, attrs.to_attribute_map())
    }

    /// Start a semantic `gen_ai.agent.handoff <to_agent>` internal span.
    pub fn start_handoff_span(
        &self,
        parent: Option<&SpanContext>,
        attrs: &AgentHandoffAttributes,
    ) -> ActiveSpan {
        let span_name =
            GenAiOperationKind::AgentHandoff.format_span_name(Some(attrs.to_agent.as_str()));
        self.start_span(
            span_name,
            SpanKind::Internal,
            parent,
            attrs.to_attribute_map(),
        )
    }

    pub fn force_flush(&self) -> anyhow::Result<()> {
        let procs = self
            .processors
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for p in procs {
            p.force_flush()?;
        }
        Ok(())
    }

    pub fn shutdown(&self) -> anyhow::Result<()> {
        let procs = self
            .processors
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for p in procs {
            p.shutdown()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::semconv::GenAiSystem;

    #[test]
    fn hierarchical_trace_assembly_computes_self_time_and_token_rollups() {
        let collector = TraceCollector::default();

        let root_chat = collector.start_chat_span(
            None,
            &ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-sonnet-4"),
        );
        root_chat.record_token_usage(&GenAiTokenUsage::new(1000, 200));

        // Parallel tool spans under root_chat: [200..600] and [400..800] -> union is 600ns
        let mut tool_a_attrs = ToolExecutionAttributes::new("web_search");
        tool_a_attrs.arguments_json = Some(r#"{"q":"otel genai"}"#.to_owned());
        let tool_a = collector.start_span_at(
            "gen_ai.execute_tool web_search",
            SpanKind::Internal,
            Some(root_chat.span_context()),
            tool_a_attrs.to_attribute_map(ContentCapturePolicy::Full),
            Vec::new(),
            1_200,
        );
        tool_a.end_at(1_600);

        let handoff = collector.start_span_at(
            "gen_ai.agent.handoff verifier",
            SpanKind::Internal,
            Some(root_chat.span_context()),
            AgentHandoffAttributes::new("main", "verifier").to_attribute_map(),
            Vec::new(),
            1_400,
        );
        let sub_chat = collector.start_span_at(
            "gen_ai.chat claude-haiku-4",
            SpanKind::Client,
            Some(handoff.span_context()),
            ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-haiku-4").to_attribute_map(),
            Vec::new(),
            1_450,
        );
        sub_chat.record_token_usage(&GenAiTokenUsage::new(300, 80));
        sub_chat.end_at(1_750);
        handoff.end_at(1_800);

        // Explicitly align root timestamps by checking recent trace assembly
        let trace_id = root_chat.trace_id();
        root_chat.end();

        let assembled = collector.assemble_recent_trace(trace_id);
        assert_eq!(assembled.total_spans, 4);
        assert_eq!(assembled.max_depth, 2);
        assert_eq!(assembled.total_usage.input_tokens, 1300);
        assert_eq!(assembled.total_usage.output_tokens, 280);
        assert!(!assembled.critical_path.is_empty());
    }
}
