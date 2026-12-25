//! Speedscope v1 (`speedscope.app`) & Brendan Gregg Folded Stack Flamegraph Exporter.
//!
//! Exports hierarchical `AssembledTrace` call trees into:
//! 1. **Speedscope v1 JSON** (`https://www.speedscope.app/file-format-schema.json`) supporting
//!    both `evented` (`"O"` / `"C"` properly nested open/close frame events in microseconds)
//!    and `sampled` collapsed-stack profiles weighted by **Latency** or **GenAI Tokens**!
//! 2. **Brendan Gregg Folded Stack text** (`frame_a;frame_b;frame_c <weight>`) compatible with
//!    `flamegraph.pl` and `inferno`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::observability::collector::{AssembledSpanNode, AssembledTrace};

pub const SPEEDSCOPE_SCHEMA_URL: &str = "https://www.speedscope.app/file-format-schema.json";

/// Weighting metric used when building sampled/folded flamegraphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FlamegraphWeightKind {
    /// Exclusive self-duration in microseconds (`node.self_duration_ns / 1_000`).
    #[default]
    SelfDurationMicros,
    /// Direct GenAI tokens (`input + output + cache + reasoning`) consumed by each span.
    DirectTokens,
}

impl FlamegraphWeightKind {
    pub const fn speedscope_unit(self) -> &'static str {
        match self {
            Self::SelfDurationMicros => "microseconds",
            Self::DirectTokens => "none",
        }
    }
}

/// Deduplicated frame entry inside Speedscope `shared.frames`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedscopeFrame {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedscopeShared {
    pub frames: Vec<SpeedscopeFrame>,
}

/// Single open (`"O"`) or close (`"C"`) event inside a Speedscope `evented` profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeedscopeFrameEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub frame: usize,
    pub at: f64,
}

/// Speedscope Profile (`evented` or `sampled`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SpeedscopeProfile {
    Evented {
        name: String,
        unit: String,
        #[serde(rename = "startValue")]
        start_value: f64,
        #[serde(rename = "endValue")]
        end_value: f64,
        events: Vec<SpeedscopeFrameEvent>,
    },
    Sampled {
        name: String,
        unit: String,
        #[serde(rename = "startValue")]
        start_value: f64,
        #[serde(rename = "endValue")]
        end_value: f64,
        samples: Vec<Vec<usize>>,
        weights: Vec<f64>,
    },
}

/// Top-level Speedscope v1 JSON file envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeedscopeDocument {
    #[serde(rename = "$schema")]
    pub schema: String,
    pub exporter: String,
    pub name: String,
    #[serde(rename = "activeProfileIndex")]
    pub active_profile_index: usize,
    pub shared: SpeedscopeShared,
    pub profiles: Vec<SpeedscopeProfile>,
}

impl SpeedscopeDocument {
    pub fn to_json_string(&self, pretty: bool) -> anyhow::Result<String> {
        if pretty {
            Ok(serde_json::to_string_pretty(self)?)
        } else {
            Ok(serde_json::to_string(self)?)
        }
    }
}

/// Flamegraph exporter targeting Speedscope v1 JSON and Brendan Gregg folded-stack formats.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpeedscopeExporter;

impl SpeedscopeExporter {
    /// Export an `AssembledTrace` into a dual-profile Speedscope JSON document containing:
    /// - Profile 0: `evented` wall-clock timeline flamegraph (microseconds)
    /// - Profile 1: `sampled` latency self-time flamegraph (microseconds)
    /// - Profile 2 (when tokens > 0): `sampled` GenAI token consumption flamegraph!
    pub fn export_trace(trace: &AssembledTrace) -> SpeedscopeDocument {
        let mut frame_index_map: BTreeMap<(String, Option<String>), usize> = BTreeMap::new();
        let mut frames: Vec<SpeedscopeFrame> = Vec::new();

        let mut intern_frame = |node: &AssembledSpanNode| -> usize {
            let summary = node.span.extract_genai_summary();
            let file_hint = summary
                .system
                .or(summary.agent_name)
                .or_else(|| Some(node.span.resource.service_name.clone()));
            let key = (node.span.name.clone(), file_hint.clone());
            if let Some(&idx) = frame_index_map.get(&key) {
                idx
            } else {
                let idx = frames.len();
                frames.push(SpeedscopeFrame {
                    name: node.span.name.clone(),
                    file: file_hint,
                });
                frame_index_map.insert(key, idx);
                idx
            }
        };

        // Pre-intern all nodes in tree order
        fn intern_all<F: FnMut(&AssembledSpanNode) -> usize>(
            node: &AssembledSpanNode,
            intern: &mut F,
        ) {
            intern(node);
            for child in &node.children {
                intern_all(child, intern);
            }
        }
        for root in &trace.roots {
            intern_all(root, &mut intern_frame);
        }

        let origin_ns = trace.trace_start_ns;
        let mut evented_events = Vec::new();
        let mut max_cursor_us = 0.0f64;

        // Speedscope `evented` profiles require strictly non-overlapping nested stack open/close times
        // within a single thread profile; serialize depth-first clamping sibling starts monotonically.
        for root in &trace.roots {
            emit_nested_evented(
                root,
                origin_ns,
                &frame_index_map,
                &mut max_cursor_us,
                &mut evented_events,
            );
        }

        let mut latency_samples = Vec::new();
        let mut latency_weights = Vec::new();
        let mut latency_total = 0.0f64;

        let mut token_samples = Vec::new();
        let mut token_weights = Vec::new();
        let mut token_total = 0.0f64;

        for root in &trace.roots {
            let mut stack = Vec::new();
            collect_sampled_stacks(
                root,
                &frame_index_map,
                &mut stack,
                &mut latency_samples,
                &mut latency_weights,
                &mut latency_total,
                &mut token_samples,
                &mut token_weights,
                &mut token_total,
            );
        }

        let mut profiles = vec![
            SpeedscopeProfile::Evented {
                name: format!("Trace {} (Timeline)", trace.trace_id),
                unit: "microseconds".to_owned(),
                start_value: 0.0,
                end_value: max_cursor_us,
                events: evented_events,
            },
            SpeedscopeProfile::Sampled {
                name: format!("Trace {} (Self Latency)", trace.trace_id),
                unit: FlamegraphWeightKind::SelfDurationMicros
                    .speedscope_unit()
                    .to_owned(),
                start_value: 0.0,
                end_value: latency_total,
                samples: latency_samples,
                weights: latency_weights,
            },
        ];

        if token_total > 0.0 {
            profiles.push(SpeedscopeProfile::Sampled {
                name: format!("Trace {} (GenAI Tokens)", trace.trace_id),
                unit: FlamegraphWeightKind::DirectTokens
                    .speedscope_unit()
                    .to_owned(),
                start_value: 0.0,
                end_value: token_total,
                samples: token_samples,
                weights: token_weights,
            });
        }

        SpeedscopeDocument {
            schema: SPEEDSCOPE_SCHEMA_URL.to_owned(),
            exporter: format!("aumn-agent@{}", env!("CARGO_PKG_VERSION")),
            name: format!("trace-{}", trace.trace_id),
            active_profile_index: 0,
            shared: SpeedscopeShared { frames },
            profiles,
        }
    }

    /// Export Brendan Gregg folded-stack lines (`root_span;child_span <weight>\n`) across one or more traces.
    pub fn export_folded_stacks(
        traces: &[AssembledTrace],
        weight_kind: FlamegraphWeightKind,
    ) -> String {
        let mut collapsed: BTreeMap<String, u64> = BTreeMap::new();

        fn walk(
            node: &AssembledSpanNode,
            path: &mut Vec<String>,
            weight_kind: FlamegraphWeightKind,
            collapsed: &mut BTreeMap<String, u64>,
        ) {
            let clean_name = node.span.name.replace([';', '\n', '\r'], "_");
            path.push(clean_name);

            let weight = match weight_kind {
                FlamegraphWeightKind::SelfDurationMicros => (node.self_duration_ns / 1_000).max(1),
                FlamegraphWeightKind::DirectTokens => {
                    node.span.extract_genai_summary().usage.total_tokens()
                }
            };
            if weight > 0 {
                let key = path.join(";");
                let slot = collapsed.entry(key).or_insert(0);
                *slot = slot.saturating_add(weight);
            }
            for child in &node.children {
                walk(child, path, weight_kind, collapsed);
            }
            path.pop();
        }

        for trace in traces {
            let mut path = Vec::new();
            for root in &trace.roots {
                walk(root, &mut path, weight_kind, &mut collapsed);
            }
        }

        let mut out = String::new();
        for (stack, weight) in collapsed {
            out.push_str(&format!("{stack} {weight}\n"));
        }
        out
    }
}

fn lookup_frame_idx(
    node: &AssembledSpanNode,
    frame_index_map: &BTreeMap<(String, Option<String>), usize>,
) -> usize {
    let summary = node.span.extract_genai_summary();
    let file_hint = summary
        .system
        .or(summary.agent_name)
        .or_else(|| Some(node.span.resource.service_name.clone()));
    frame_index_map
        .get(&(node.span.name.clone(), file_hint))
        .copied()
        .unwrap_or(0)
}

fn emit_nested_evented(
    node: &AssembledSpanNode,
    origin_ns: u64,
    frame_index_map: &BTreeMap<(String, Option<String>), usize>,
    cursor_us: &mut f64,
    events: &mut Vec<SpeedscopeFrameEvent>,
) {
    let frame_idx = lookup_frame_idx(node, frame_index_map);
    let raw_start_us =
        (node.span.start_time_unix_nano.saturating_sub(origin_ns) as f64) / 1_000.0;
    let raw_end_us = (node.span.end_time_unix_nano.saturating_sub(origin_ns) as f64) / 1_000.0;

    let open_at = raw_start_us.max(*cursor_us);
    *cursor_us = open_at;
    events.push(SpeedscopeFrameEvent {
        event_type: "O".to_owned(),
        frame: frame_idx,
        at: open_at,
    });

    for child in &node.children {
        emit_nested_evented(child, origin_ns, frame_index_map, cursor_us, events);
    }

    let min_close = (*cursor_us).max(open_at + 1.0);
    let close_at = raw_end_us.max(min_close);
    *cursor_us = close_at;
    events.push(SpeedscopeFrameEvent {
        event_type: "C".to_owned(),
        frame: frame_idx,
        at: close_at,
    });
}

#[allow(clippy::too_many_arguments)]
fn collect_sampled_stacks(
    node: &AssembledSpanNode,
    frame_index_map: &BTreeMap<(String, Option<String>), usize>,
    stack: &mut Vec<usize>,
    lat_samples: &mut Vec<Vec<usize>>,
    lat_weights: &mut Vec<f64>,
    lat_total: &mut f64,
    tok_samples: &mut Vec<Vec<usize>>,
    tok_weights: &mut Vec<f64>,
    tok_total: &mut f64,
) {
    let frame_idx = lookup_frame_idx(node, frame_index_map);
    stack.push(frame_idx);

    let self_us = ((node.self_duration_ns as f64) / 1_000.0).max(1.0);
    lat_samples.push(stack.clone());
    lat_weights.push(self_us);
    *lat_total += self_us;

    let direct_toks = node.span.extract_genai_summary().usage.total_tokens();
    if direct_toks > 0 {
        let w = direct_toks as f64;
        tok_samples.push(stack.clone());
        tok_weights.push(w);
        *tok_total += w;
    }

    for child in &node.children {
        collect_sampled_stacks(
            child,
            frame_index_map,
            stack,
            lat_samples,
            lat_weights,
            lat_total,
            tok_samples,
            tok_weights,
            tok_total,
        );
    }
    stack.pop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        ChatSpanAttributes, GenAiSystem, GenAiTokenUsage, ToolExecutionAttributes,
    };

    #[test]
    fn speedscope_and_folded_stack_exporters_produce_balanced_profiles() {
        let collector = TraceCollector::default();
        let mut chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-sonnet-4");
        chat.usage = Some(GenAiTokenUsage::new(600, 150));
        let root = collector.start_chat_span(None, &chat);
        let tool = collector.start_tool_span(
            Some(root.span_context()),
            &ToolExecutionAttributes::new("read_file"),
        );
        tool.end();
        let tid = root.trace_id();
        root.end();

        let assembled = collector.assemble_recent_trace(tid);
        let doc = SpeedscopeExporter::export_trace(&assembled);
        assert_eq!(doc.shared.frames.len(), 2);
        // Evented + Self Latency + GenAI Tokens = 3 profiles!
        assert_eq!(doc.profiles.len(), 3);

        let folded = SpeedscopeExporter::export_folded_stacks(
            std::slice::from_ref(&assembled),
            FlamegraphWeightKind::DirectTokens,
        );
        assert!(folded.contains("gen_ai.chat claude-sonnet-4 750"));
    }
}
