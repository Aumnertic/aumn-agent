//! Chrome Trace Event Format (`traceEvents`) & Perfetto Flamegraph JSON Exporter.
//!
//! Exports OpenTelemetry GenAI `SpanData` slices and `AssembledTrace` trees into
//! standard Chrome `about://tracing` / Perfetto UI JSON documents (`displayTimeUnit: "ms"`),
//! assigning process (`pid`) lanes by `service.name`, non-overlapping thread (`tid`)
//! swimlanes per subagent/concurrency track, `ph: "X"` complete intervals, `ph: "i"`
//! instant span events, and `ph: "s"`/`ph: "f"` causal flow arrows across agent handoffs!

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::observability::collector::AssembledTrace;
use crate::observability::semconv::AttributeValue;
use crate::observability::span::SpanData;

/// Single event entry conforming to the Chrome Trace Event Format JSON Object specification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChromeTraceEvent {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cat: Option<String>,
    pub ph: String,
    pub pid: u32,
    pub tid: u32,
    /// Timestamp in microseconds (`ts`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<f64>,
    /// Duration in microseconds (`dur`) for `ph == "X"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dur: Option<f64>,
    /// Scope (`"t"` = thread, `"p"` = process, `"g"` = global) for `ph == "i"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s: Option<String>,
    /// Flow correlation identifier for `ph == "s"` and `ph == "f"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cname: Option<String>,
    pub args: BTreeMap<String, Value>,
}

/// Complete Chrome Trace JSON Object envelope loadable directly in Perfetto UI or `chrome://tracing`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChromeTraceDocument {
    #[serde(rename = "traceEvents")]
    pub trace_events: Vec<ChromeTraceEvent>,
    #[serde(rename = "displayTimeUnit")]
    pub display_time_unit: String,
    pub metadata: BTreeMap<String, Value>,
}

impl ChromeTraceDocument {
    pub fn to_json_string(&self, pretty: bool) -> anyhow::Result<String> {
        if pretty {
            Ok(serde_json::to_string_pretty(self)?)
        } else {
            Ok(serde_json::to_string(self)?)
        }
    }
}

/// Exporter converting OpenTelemetry GenAI spans into Chrome `traceEvents` documents.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChromeTraceExporter {
    /// Normalize timestamps relative to the earliest span start (`0.0 us`) for compact Perfetto rendering.
    pub relative_timestamps: bool,
    /// Emit `ph: "s"` -> `ph: "f"` causal flow arrows on `SpanLink`s and `gen_ai.agent.handoff` spans.
    pub emit_flow_arrows: bool,
}

impl ChromeTraceExporter {
    pub const fn new(relative_timestamps: bool, emit_flow_arrows: bool) -> Self {
        Self {
            relative_timestamps,
            emit_flow_arrows,
        }
    }

    pub fn export_assembled_trace(&self, trace: &AssembledTrace) -> ChromeTraceDocument {
        let mut spans = Vec::with_capacity(trace.total_spans);
        fn flatten(node: &crate::observability::collector::AssembledSpanNode, out: &mut Vec<SpanData>) {
            out.push(node.span.clone());
            for child in &node.children {
                flatten(child, out);
            }
        }
        for root in &trace.roots {
            flatten(root, &mut spans);
        }
        self.export_spans(&spans)
    }

    pub fn export_spans(&self, spans: &[SpanData]) -> ChromeTraceDocument {
        if spans.is_empty() {
            return ChromeTraceDocument {
                trace_events: Vec::new(),
                display_time_unit: "ms".to_owned(),
                metadata: BTreeMap::new(),
            };
        }

        let mut sorted: Vec<&SpanData> = spans.iter().collect();
        sorted.sort_by_key(|s| (s.start_time_unix_nano, s.span_id));

        let origin_ns = if self.relative_timestamps {
            sorted
                .iter()
                .map(|s| s.start_time_unix_nano)
                .min()
                .unwrap_or(0)
        } else {
            0
        };

        let mut pid_by_service: BTreeMap<String, u32> = BTreeMap::new();
        let mut next_pid = 1u32;
        // Per `(pid, agent_group)` maintain swimlane end timestamps so overlapping sibling spans pack cleanly!
        let mut agent_lanes: BTreeMap<(u32, String), Vec<(u32, u64)>> = BTreeMap::new();
        let mut next_tid_by_pid: BTreeMap<u32, u32> = BTreeMap::new();
        let mut span_placement: BTreeMap<crate::observability::ids::SpanId, (u32, u32, f64, f64)> =
            BTreeMap::new();

        let mut events: Vec<ChromeTraceEvent> = Vec::new();

        for span in &sorted {
            let service = &span.resource.service_name;
            let pid = *pid_by_service.entry(service.clone()).or_insert_with(|| {
                let p = next_pid;
                next_pid += 1;
                let mut meta_args = BTreeMap::new();
                meta_args.insert("name".to_owned(), Value::String(service.clone()));
                events.push(ChromeTraceEvent {
                    name: "process_name".to_owned(),
                    cat: Some("__metadata".to_owned()),
                    ph: "M".to_owned(),
                    pid: p,
                    tid: 0,
                    ts: None,
                    dur: None,
                    s: None,
                    id: None,
                    bp: None,
                    cname: None,
                    args: meta_args,
                });
                p
            });

            let summary = span.extract_genai_summary();
            let agent_group = summary
                .agent_name
                .clone()
                .unwrap_or_else(|| "main_agent".to_owned());

            let lanes = agent_lanes
                .entry((pid, agent_group.clone()))
                .or_default();
            let tid = if let Some((existing_tid, lane_end_ns)) = lanes
                .iter_mut()
                .find(|(_, end_ns)| *end_ns <= span.start_time_unix_nano)
            {
                *lane_end_ns = span.end_time_unix_nano;
                *existing_tid
            } else {
                let counter = next_tid_by_pid.entry(pid).or_insert(1);
                let allocated = *counter;
                *counter += 1;
                let lane_num = lanes.len() + 1;
                lanes.push((allocated, span.end_time_unix_nano));

                let mut meta_args = BTreeMap::new();
                meta_args.insert(
                    "name".to_owned(),
                    Value::String(format!("{agent_group} #{lane_num}")),
                );
                events.push(ChromeTraceEvent {
                    name: "thread_name".to_owned(),
                    cat: Some("__metadata".to_owned()),
                    ph: "M".to_owned(),
                    pid,
                    tid: allocated,
                    ts: None,
                    dur: None,
                    s: None,
                    id: None,
                    bp: None,
                    cname: None,
                    args: meta_args,
                });
                allocated
            };

            let ts_us = (span.start_time_unix_nano.saturating_sub(origin_ns) as f64) / 1_000.0;
            let dur_us = ((span.duration_ns() as f64) / 1_000.0).max(1.0);
            span_placement.insert(span.span_id, (pid, tid, ts_us, ts_us + dur_us));

            let category = summary
                .operation
                .clone()
                .unwrap_or_else(|| span.kind.as_str().to_ascii_lowercase());
            let cname = Some(color_name_for(span.status.is_error(), &category).to_owned());

            let mut args = attributes_to_json_map(&span.attributes);
            args.insert("trace_id".to_owned(), Value::String(span.trace_id.to_hex()));
            args.insert("span_id".to_owned(), Value::String(span.span_id.to_hex()));
            if let Some(pid_span) = span.parent_span_id {
                args.insert("parent_span_id".to_owned(), Value::String(pid_span.to_hex()));
            }
            if let Some(err_msg) = span.status.message() {
                args.insert("error.message".to_owned(), Value::String(err_msg.to_owned()));
            }

            events.push(ChromeTraceEvent {
                name: span.name.clone(),
                cat: Some(category.clone()),
                ph: "X".to_owned(),
                pid,
                tid,
                ts: Some(ts_us),
                dur: Some(dur_us),
                s: None,
                id: None,
                bp: None,
                cname,
                args,
            });

            // Emit span events as `ph: "i"` thread-scoped instant markers
            for ev in &span.events {
                let ev_ts_us =
                    (ev.timestamp_unix_nano.saturating_sub(origin_ns) as f64) / 1_000.0;
                events.push(ChromeTraceEvent {
                    name: ev.name.clone(),
                    cat: Some("event".to_owned()),
                    ph: "i".to_owned(),
                    pid,
                    tid,
                    ts: Some(ev_ts_us.max(ts_us)),
                    dur: None,
                    s: Some("t".to_owned()),
                    id: None,
                    bp: None,
                    cname: None,
                    args: attributes_to_json_map(&ev.attributes),
                });
            }
        }

        // Emit causal flow arrows (`ph: "s"` -> `ph: "f"`) across cross-thread parent->child handoffs and SpanLinks
        if self.emit_flow_arrows {
            let mut next_flow_id = 1u64;
            for span in &sorted {
                let Some(&(dst_pid, dst_tid, dst_start_us, _)) =
                    span_placement.get(&span.span_id)
                else {
                    continue;
                };
                if let Some(parent_id) = span.parent_span_id
                    && let Some(&(src_pid, src_tid, src_start_us, src_end_us)) =
                        span_placement.get(&parent_id)
                    && (src_pid != dst_pid || src_tid != dst_tid)
                {
                    let fid = next_flow_id;
                    next_flow_id += 1;
                    let depart_us = dst_start_us.clamp(src_start_us, src_end_us);
                    events.push(ChromeTraceEvent {
                        name: "handoff_flow".to_owned(),
                        cat: Some("flow".to_owned()),
                        ph: "s".to_owned(),
                        pid: src_pid,
                        tid: src_tid,
                        ts: Some(depart_us),
                        dur: None,
                        s: None,
                        id: Some(fid),
                        bp: None,
                        cname: None,
                        args: BTreeMap::new(),
                    });
                    events.push(ChromeTraceEvent {
                        name: "handoff_flow".to_owned(),
                        cat: Some("flow".to_owned()),
                        ph: "f".to_owned(),
                        pid: dst_pid,
                        tid: dst_tid,
                        ts: Some(dst_start_us),
                        dur: None,
                        s: None,
                        id: Some(fid),
                        bp: Some("e".to_owned()),
                        cname: None,
                        args: BTreeMap::new(),
                    });
                }
            }
        }

        let mut metadata = BTreeMap::new();
        metadata.insert(
            "generator".to_owned(),
            Value::String("aumn-agent.observability".to_owned()),
        );
        metadata.insert("span_count".to_owned(), json!(spans.len()));

        ChromeTraceDocument {
            trace_events: events,
            display_time_unit: "ms".to_owned(),
            metadata,
        }
    }
}

fn color_name_for(is_error: bool, category: &str) -> &'static str {
    if is_error {
        "terrible"
    } else {
        match category {
            "chat" | "text_completion" => "good",
            "execute_tool" => "olive",
            "agent.handoff" => "rail_response",
            "embeddings" => "thread_state_runnable",
            _ => "generic_work",
        }
    }
}

fn attributes_to_json_map(attrs: &BTreeMap<String, AttributeValue>) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for (k, v) in attrs {
        let jv = match v {
            AttributeValue::String(s) => Value::String(s.clone()),
            AttributeValue::Bool(b) => Value::Bool(*b),
            AttributeValue::I64(i) => json!(i),
            AttributeValue::F64(f) => json!(f),
            AttributeValue::StringArray(a) => json!(a),
            AttributeValue::BoolArray(a) => json!(a),
            AttributeValue::I64Array(a) => json!(a),
            AttributeValue::F64Array(a) => json!(a),
        };
        out.insert(k.clone(), jv);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{
        AgentHandoffAttributes, ChatSpanAttributes, GenAiSystem,
    };

    #[test]
    fn chrome_trace_exporter_packs_swimlanes_and_emits_cross_agent_flow_arrows() {
        let collector = TraceCollector::default();
        let mut root_chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-sonnet-4");
        root_chat.agent_name = Some("orchestrator".to_owned());
        let root = collector.start_chat_span(None, &root_chat);
        root.record_genai_message_event("user", "delegate task");

        let handoff = collector.start_handoff_span(
            Some(root.span_context()),
            &AgentHandoffAttributes::new("orchestrator", "researcher"),
        );
        handoff.end();
        let tid = root.trace_id();
        root.end();

        let assembled = collector.assemble_recent_trace(tid);
        let exporter = ChromeTraceExporter::new(true, true);
        let doc = exporter.export_assembled_trace(&assembled);

        assert!(doc.trace_events.iter().any(|e| e.ph == "X"));
        assert!(doc.trace_events.iter().any(|e| e.ph == "i"));
        assert!(doc.trace_events.iter().any(|e| e.ph == "s"));
        assert!(doc.trace_events.iter().any(|e| e.ph == "f"));
    }
}
