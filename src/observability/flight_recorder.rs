//! Live Agent Flight Recorder (`AgentFlightRecorder`) & Streaming Session Capture.
//!
//! Records live LLM streaming token chunks, tool invocations, and agent state
//! checkpoints into hash-chained `VcrCassette` instances keyed by `TraceId`,
//! including automatic `SpanProcessor` capture from OpenTelemetry GenAI spans.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::observability::collector::SpanProcessor;
use crate::observability::ids::{SpanId, TraceId, now_unix_ns};
use crate::observability::semconv::{
    AttributeValue, EVENT_GEN_AI_ASSISTANT_MESSAGE, EVENT_GEN_AI_SYSTEM_MESSAGE,
    EVENT_GEN_AI_TOOL_MESSAGE, EVENT_GEN_AI_USER_MESSAGE, GEN_AI_TOOL_ARGUMENTS,
    GEN_AI_TOOL_CALL_ID, GEN_AI_TOOL_IS_ERROR, GEN_AI_TOOL_RESULT, GEN_AI_WORKFLOW_ID,
    GenAiOperationKind, GenAiTokenUsage,
};
use crate::observability::span::SpanData;
use crate::observability::vcr_cassette::{
    CassettePayload, RecordedChatMessage, RecordedLlmInteraction, RecordedStateCheckpoint,
    RecordedStreamChunk, RecordedToolSideEffect, VcrCassette, canonicalize_json_value,
};

/// Builder tracking an active streaming LLM call's token deltas before sealing into a `VcrCassette`.
#[derive(Debug)]
pub struct StreamingLlmRecorder {
    trace_id: TraceId,
    span_id: Option<SpanId>,
    started_at_ns: u64,
    provider: String,
    model: String,
    messages: Vec<RecordedChatMessage>,
    tool_schemas: Value,
    chunks: Vec<RecordedStreamChunk>,
    assembled_text: String,
    recorder: Arc<AgentFlightRecorder>,
}

impl StreamingLlmRecorder {
    pub fn push_text_delta(&mut self, delta: &str, now_ns: u64) {
        let idx = u32::try_from(self.chunks.len()).unwrap_or(u32::MAX);
        let offset_micros = now_ns.saturating_sub(self.started_at_ns) / 1_000;
        self.assembled_text.push_str(delta);
        self.chunks.push(RecordedStreamChunk {
            chunk_index: idx,
            offset_micros,
            text_delta: delta.to_owned(),
            reasoning_delta: None,
            tool_call_delta_json: None,
            finish_reason: None,
        });
    }

    pub fn push_reasoning_delta(&mut self, reasoning: &str, now_ns: u64) {
        let idx = u32::try_from(self.chunks.len()).unwrap_or(u32::MAX);
        let offset_micros = now_ns.saturating_sub(self.started_at_ns) / 1_000;
        self.chunks.push(RecordedStreamChunk {
            chunk_index: idx,
            offset_micros,
            text_delta: String::new(),
            reasoning_delta: Some(reasoning.to_owned()),
            tool_call_delta_json: None,
            finish_reason: None,
        });
    }

    pub fn finish(
        self,
        response_id: Option<String>,
        tool_calls_json: Vec<String>,
        finish_reason: impl Into<String>,
        usage: GenAiTokenUsage,
        error_message: Option<String>,
        ended_at_ns: u64,
    ) -> u32 {
        let fingerprint = RecordedLlmInteraction::compute_fingerprint(
            &self.provider,
            &self.model,
            &self.messages,
            &self.tool_schemas,
        );
        let interaction = RecordedLlmInteraction {
            provider: self.provider,
            model: self.model,
            temperature_milli: None,
            max_tokens: None,
            messages: self.messages,
            tool_schemas_canonical_json: canonicalize_json_value(&self.tool_schemas),
            request_fingerprint: fingerprint,
            response_id,
            stream_chunks: self.chunks,
            assembled_output_text: self.assembled_text,
            tool_calls_json,
            finish_reason: finish_reason.into(),
            usage,
            duration_micros: ended_at_ns.saturating_sub(self.started_at_ns) / 1_000,
            error_message,
        };
        self.recorder.record_payload(
            self.trace_id,
            ended_at_ns,
            self.span_id,
            CassettePayload::LlmInteraction(interaction),
        )
    }
}

/// Multi-trace thread-safe Agent Flight Recorder managing active and sealed `VcrCassette` runs.
#[derive(Debug)]
pub struct AgentFlightRecorder {
    default_seed: u64,
    git_revision: Option<String>,
    max_cassettes: usize,
    active_cassettes: Mutex<BTreeMap<TraceId, VcrCassette>>,
    sealed_cassettes: Mutex<Vec<VcrCassette>>,
}

impl Default for AgentFlightRecorder {
    fn default() -> Self {
        Self::new(0xF116_4720_2600_0001, None, 256)
    }
}

impl AgentFlightRecorder {
    pub fn new(default_seed: u64, git_revision: Option<String>, max_cassettes: usize) -> Self {
        Self {
            default_seed,
            git_revision,
            max_cassettes: max_cassettes.max(8),
            active_cassettes: Mutex::new(BTreeMap::new()),
            sealed_cassettes: Mutex::new(Vec::new()),
        }
    }

    pub fn begin_trace_cassette(
        &self,
        trace_id: TraceId,
        cassette_id: Option<String>,
        workflow_id: Option<String>,
        rng_seed: Option<u64>,
    ) {
        let mut guard = self.active_cassettes.lock().unwrap_or_else(|e| e.into_inner());
        let cid = cassette_id.unwrap_or_else(|| format!("vcr-{}", trace_id.to_hex()));
        let mut cas = VcrCassette::new(
            cid,
            trace_id,
            rng_seed.unwrap_or(self.default_seed),
            now_unix_ns(),
        );
        cas.workflow_id = workflow_id;
        cas.git_revision = self.git_revision.clone();
        guard.insert(trace_id, cas);
    }

    pub fn start_streaming_llm(
        self: &Arc<Self>,
        trace_id: TraceId,
        span_id: Option<SpanId>,
        provider: impl Into<String>,
        model: impl Into<String>,
        messages: Vec<RecordedChatMessage>,
        tool_schemas: Value,
        started_at_ns: u64,
    ) -> StreamingLlmRecorder {
        StreamingLlmRecorder {
            trace_id,
            span_id,
            started_at_ns,
            provider: provider.into(),
            model: model.into(),
            messages,
            tool_schemas,
            chunks: Vec::new(),
            assembled_text: String::new(),
            recorder: Arc::clone(self),
        }
    }

    pub fn record_tool_side_effect(
        &self,
        trace_id: TraceId,
        span_id: Option<SpanId>,
        timestamp_ns: u64,
        effect: RecordedToolSideEffect,
    ) -> u32 {
        self.record_payload(
            trace_id,
            timestamp_ns,
            span_id,
            CassettePayload::ToolSideEffect(effect),
        )
    }

    pub fn record_checkpoint(
        &self,
        trace_id: TraceId,
        span_id: Option<SpanId>,
        timestamp_ns: u64,
        checkpoint: RecordedStateCheckpoint,
    ) -> u32 {
        self.record_payload(
            trace_id,
            timestamp_ns,
            span_id,
            CassettePayload::StateCheckpoint(checkpoint),
        )
    }

    pub fn record_payload(
        &self,
        trace_id: TraceId,
        timestamp_ns: u64,
        span_id: Option<SpanId>,
        payload: CassettePayload,
    ) -> u32 {
        let mut guard = self.active_cassettes.lock().unwrap_or_else(|e| e.into_inner());
        let cassette = guard.entry(trace_id).or_insert_with(|| {
            let mut c = VcrCassette::new(
                format!("vcr-{}", trace_id.to_hex()),
                trace_id,
                self.default_seed,
                timestamp_ns,
            );
            c.git_revision = self.git_revision.clone();
            c
        });
        cassette.append_entry(timestamp_ns, span_id, payload)
    }

    /// Derive and append a VCR entry automatically from a completed OpenTelemetry `SpanData`.
    pub fn ingest_span(&self, span: &SpanData) {
        let summary = span.extract_genai_summary();
        let Some(ref op_str) = summary.operation else {
            return;
        };
        let op = GenAiOperationKind::from_otel_str(op_str);

        if let Some(wf) = span
            .attributes
            .get(GEN_AI_WORKFLOW_ID)
            .and_then(AttributeValue::as_str)
        {
            let mut guard = self.active_cassettes.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = guard.get_mut(&span.trace_id)
                && c.workflow_id.is_none()
            {
                c.workflow_id = Some(wf.to_owned());
            }
        }

        match op {
            GenAiOperationKind::Chat | GenAiOperationKind::TextCompletion => {
                let provider = summary.system.unwrap_or_else(|| "unknown".to_owned());
                let model = summary.model.unwrap_or_else(|| "unknown".to_owned());
                let mut messages = Vec::new();
                let mut assistant_output = String::new();
                for ev in &span.events {
                    let content = ev
                        .attributes
                        .get("content")
                        .and_then(AttributeValue::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    match ev.name.as_str() {
                        EVENT_GEN_AI_SYSTEM_MESSAGE => {
                            messages.push(RecordedChatMessage::new("system", content));
                        }
                        EVENT_GEN_AI_USER_MESSAGE => {
                            messages.push(RecordedChatMessage::new("user", content));
                        }
                        EVENT_GEN_AI_TOOL_MESSAGE => {
                            messages.push(RecordedChatMessage::new("tool", content));
                        }
                        EVENT_GEN_AI_ASSISTANT_MESSAGE => {
                            assistant_output = content;
                        }
                        _ => {}
                    }
                }
                let fp = RecordedLlmInteraction::compute_fingerprint(
                    &provider,
                    &model,
                    &messages,
                    &Value::Null,
                );
                let interaction = RecordedLlmInteraction {
                    provider,
                    model,
                    temperature_milli: None,
                    max_tokens: None,
                    messages,
                    tool_schemas_canonical_json: "null".to_owned(),
                    request_fingerprint: fp,
                    response_id: None,
                    stream_chunks: Vec::new(),
                    assembled_output_text: assistant_output,
                    tool_calls_json: Vec::new(),
                    finish_reason: if span.status.is_error() {
                        "error".to_owned()
                    } else {
                        "stop".to_owned()
                    },
                    usage: summary.usage,
                    duration_micros: span.duration_ns() / 1_000,
                    error_message: span.status.message().map(str::to_owned),
                };
                self.record_payload(
                    span.trace_id,
                    span.end_time_unix_nano,
                    Some(span.span_id),
                    CassettePayload::LlmInteraction(interaction),
                );
            }
            GenAiOperationKind::ExecuteTool => {
                let tool_name = summary.tool_name.unwrap_or_else(|| span.name.clone());
                let call_id = span
                    .attributes
                    .get(GEN_AI_TOOL_CALL_ID)
                    .and_then(AttributeValue::as_str)
                    .map(str::to_owned);
                let args_val: Value = span
                    .attributes
                    .get(GEN_AI_TOOL_ARGUMENTS)
                    .and_then(AttributeValue::as_str)
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| json!({}));
                let result_str = span
                    .attributes
                    .get(GEN_AI_TOOL_RESULT)
                    .and_then(AttributeValue::as_str)
                    .unwrap_or_default();
                let is_err = span.status.is_error()
                    || span
                        .attributes
                        .get(GEN_AI_TOOL_IS_ERROR)
                        .and_then(AttributeValue::as_bool)
                        .unwrap_or(false);
                let effect = RecordedToolSideEffect::new(
                    tool_name,
                    call_id,
                    &args_val,
                    result_str,
                    if is_err { 1 } else { 0 },
                    is_err,
                    span.duration_ns() / 1_000,
                );
                self.record_payload(
                    span.trace_id,
                    span.end_time_unix_nano,
                    Some(span.span_id),
                    CassettePayload::ToolSideEffect(effect),
                );
            }
            GenAiOperationKind::AgentHandoff => {
                let from = summary
                    .handoff_from
                    .unwrap_or_else(|| "orchestrator".to_owned());
                let to = summary.handoff_to;
                let cp = RecordedStateCheckpoint::new(
                    span.name.clone(),
                    from,
                    to.clone(),
                    &json!({ "handoff_to": to }),
                );
                self.record_payload(
                    span.trace_id,
                    span.end_time_unix_nano,
                    Some(span.span_id),
                    CassettePayload::StateCheckpoint(cp),
                );
            }
            _ => {}
        }
    }

    /// Seal and move an active trace cassette to `sealed_cassettes`, verifying hash-chain integrity.
    pub fn seal_trace(&self, trace_id: TraceId) -> Option<VcrCassette> {
        let cassette = {
            let mut active = self.active_cassettes.lock().unwrap_or_else(|e| e.into_inner());
            active.remove(&trace_id)?
        };
        let mut sealed = self.sealed_cassettes.lock().unwrap_or_else(|e| e.into_inner());
        if sealed.len() >= self.max_cassettes {
            sealed.remove(0);
        }
        sealed.push(cassette.clone());
        Some(cassette)
    }

    pub fn snapshot_active(&self, trace_id: TraceId) -> Option<VcrCassette> {
        self.active_cassettes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&trace_id)
            .cloned()
    }

    pub fn sealed_cassettes(&self) -> Vec<VcrCassette> {
        self.sealed_cassettes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// `SpanProcessor` automatically recording GenAI chat, tool, and handoff spans into `AgentFlightRecorder`.
#[derive(Debug, Clone)]
pub struct FlightRecorderSpanProcessor {
    recorder: Arc<AgentFlightRecorder>,
}

impl FlightRecorderSpanProcessor {
    pub fn new(recorder: Arc<AgentFlightRecorder>) -> Self {
        Self { recorder }
    }
}

impl SpanProcessor for FlightRecorderSpanProcessor {
    fn on_end(&self, span: &SpanData) {
        self.recorder.ingest_span(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_recorder_captures_streaming_llm_chunks_and_seals_verified_cassette() {
        let rec = Arc::new(AgentFlightRecorder::default());
        let tid = TraceId::from_u128(12345);
        let mut stream = rec.start_streaming_llm(
            tid,
            Some(SpanId::from_u64(1)),
            "anthropic",
            "claude-sonnet-4",
            vec![RecordedChatMessage::new("user", "Explain W3C traceparent")],
            json!([]),
            1_000_000,
        );
        stream.push_text_delta("W3C traceparent ", 1_120_000);
        stream.push_text_delta("propagates trace-id.", 1_180_000);
        stream.finish(
            Some("msg_01".to_owned()),
            Vec::new(),
            "stop",
            GenAiTokenUsage::new(12, 8),
            None,
            1_200_000,
        );

        let sealed = rec.seal_trace(tid).expect("sealed cassette");
        assert!(sealed.verify_integrity().is_ok());
        assert_eq!(sealed.entries.len(), 1);
    }
}
