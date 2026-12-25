//! OpenTelemetry Span Data Model, Lifecycle Builder, Resource/Scope Descriptors,
//! and GenAI Summary Extraction.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::observability::ids::{SpanContext, SpanId, TraceFlags, TraceId, now_unix_ns};
use crate::observability::semconv::{
    AttributeLimits, AttributeValue, ContentCapturePolicy, ERROR_TYPE,
    EVENT_EXCEPTION, EVENT_GEN_AI_ASSISTANT_MESSAGE, EVENT_GEN_AI_CHOICE,
    EVENT_GEN_AI_SYSTEM_MESSAGE, EVENT_GEN_AI_TOOL_MESSAGE, EVENT_GEN_AI_USER_MESSAGE,
    EXCEPTION_MESSAGE, EXCEPTION_TYPE, GEN_AI_AGENT_HANDOFF_FROM, GEN_AI_AGENT_HANDOFF_TO,
    GEN_AI_AGENT_NAME, GEN_AI_CONVERSATION_ID, GEN_AI_OPERATION_NAME, GEN_AI_REQUEST_MODEL,
    GEN_AI_RESPONSE_MODEL, GEN_AI_SYSTEM, GEN_AI_TOOL_NAME,
    GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS, GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS,
    GEN_AI_USAGE_INPUT_TOKENS, GEN_AI_USAGE_OUTPUT_TOKENS, GEN_AI_USAGE_REASONING_TOKENS,
    GenAiTokenUsage,
};

/// OpenTelemetry `SpanKind` corresponding to OTLP integer values `1..=5`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SpanKind {
    #[default]
    Internal,
    Server,
    Client,
    Producer,
    Consumer,
}

impl SpanKind {
    pub const fn to_otlp_code(self) -> u8 {
        match self {
            Self::Internal => 1,
            Self::Server => 2,
            Self::Client => 3,
            Self::Producer => 4,
            Self::Consumer => 5,
        }
    }

    pub const fn from_otlp_code(code: u8) -> Self {
        match code {
            2 => Self::Server,
            3 => Self::Client,
            4 => Self::Producer,
            5 => Self::Consumer,
            _ => Self::Internal,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Internal => "INTERNAL",
            Self::Server => "SERVER",
            Self::Client => "CLIENT",
            Self::Producer => "PRODUCER",
            Self::Consumer => "CONSUMER",
        }
    }
}

/// OpenTelemetry `SpanStatus` (`0` = Unset, `1` = Ok, `2` = Error).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SpanStatus {
    #[default]
    Unset,
    Ok,
    Error {
        message: String,
    },
}

impl SpanStatus {
    pub const fn to_otlp_code(&self) -> u8 {
        match self {
            Self::Unset => 0,
            Self::Ok => 1,
            Self::Error { .. } => 2,
        }
    }

    pub fn from_otlp_code(code: u8, message: Option<String>) -> Self {
        match code {
            1 => Self::Ok,
            2 => Self::Error {
                message: message.unwrap_or_default(),
            },
            _ => Self::Unset,
        }
    }

    pub const fn is_error(&self) -> bool {
        matches!(self, Self::Error { .. })
    }

    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Error { message } if !message.is_empty() => Some(message.as_str()),
            _ => None,
        }
    }
}

/// Timestamped structured event recorded within a span's lifetime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpanEvent {
    pub name: String,
    pub timestamp_unix_nano: u64,
    pub attributes: BTreeMap<String, AttributeValue>,
    pub dropped_attributes_count: u32,
}

impl SpanEvent {
    pub fn new(
        name: impl Into<String>,
        timestamp_unix_nano: u64,
        attributes: BTreeMap<String, AttributeValue>,
    ) -> Self {
        Self {
            name: name.into(),
            timestamp_unix_nano,
            attributes,
            dropped_attributes_count: 0,
        }
    }
}

/// Causal link to another `SpanContext` (e.g. batch fan-in, async handoff wakeup, retry lineage).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpanLink {
    pub target_context: SpanContext,
    pub attributes: BTreeMap<String, AttributeValue>,
    pub dropped_attributes_count: u32,
}

impl SpanLink {
    pub fn new(target_context: SpanContext, attributes: BTreeMap<String, AttributeValue>) -> Self {
        Self {
            target_context,
            attributes,
            dropped_attributes_count: 0,
        }
    }
}

/// OpenTelemetry `Resource` identifying the producing service instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceDescriptor {
    pub service_name: String,
    pub service_version: String,
    pub service_instance_id: Option<String>,
    pub deployment_environment: Option<String>,
    pub extra_attributes: BTreeMap<String, AttributeValue>,
}

impl ResourceDescriptor {
    pub fn new(service_name: impl Into<String>, service_version: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            service_version: service_version.into(),
            service_instance_id: None,
            deployment_environment: None,
            extra_attributes: BTreeMap::new(),
        }
    }

    pub fn with_instance_id(mut self, instance_id: impl Into<String>) -> Self {
        self.service_instance_id = Some(instance_id.into());
        self
    }

    pub fn with_environment(mut self, env: impl Into<String>) -> Self {
        self.deployment_environment = Some(env.into());
        self
    }

    pub fn with_attribute(
        mut self,
        key: impl Into<String>,
        value: impl Into<AttributeValue>,
    ) -> Self {
        self.extra_attributes.insert(key.into(), value.into());
        self
    }

    pub fn to_attribute_map(&self) -> BTreeMap<String, AttributeValue> {
        let mut out = self.extra_attributes.clone();
        out.insert(
            "service.name".to_owned(),
            AttributeValue::from(self.service_name.as_str()),
        );
        out.insert(
            "service.version".to_owned(),
            AttributeValue::from(self.service_version.as_str()),
        );
        if let Some(ref inst) = self.service_instance_id {
            out.insert(
                "service.instance.id".to_owned(),
                AttributeValue::from(inst.as_str()),
            );
        }
        if let Some(ref env) = self.deployment_environment {
            out.insert(
                "deployment.environment".to_owned(),
                AttributeValue::from(env.as_str()),
            );
        }
        out
    }
}

impl Default for ResourceDescriptor {
    fn default() -> Self {
        Self::new("aumn-agent", env!("CARGO_PKG_VERSION"))
    }
}

/// OpenTelemetry `InstrumentationScope` identifying the library producing telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstrumentationScope {
    pub name: String,
    pub version: Option<String>,
    pub schema_url: Option<String>,
}

impl InstrumentationScope {
    pub fn new(name: impl Into<String>, version: Option<String>) -> Self {
        Self {
            name: name.into(),
            version,
            schema_url: Some("https://opentelemetry.io/schemas/1.30.0".to_owned()),
        }
    }
}

impl Default for InstrumentationScope {
    fn default() -> Self {
        Self::new(
            "aumn_agent.observability.genai",
            Some(env!("CARGO_PKG_VERSION").to_owned()),
        )
    }
}

/// Normalized GenAI metadata projected from a `SpanData` for fast indexing, FinOps pricing,
/// metrics rollup, and query filtering.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GenAiSpanSummary {
    pub system: Option<String>,
    pub operation: Option<String>,
    pub model: Option<String>,
    pub tool_name: Option<String>,
    pub agent_name: Option<String>,
    pub handoff_from: Option<String>,
    pub handoff_to: Option<String>,
    pub conversation_id: Option<String>,
    pub usage: GenAiTokenUsage,
}

/// Immutable completed span snapshot ready for `SpanProcessor` pipelines, SQLite storage, and OTLP export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpanData {
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub parent_span_id: Option<SpanId>,
    pub name: String,
    pub kind: SpanKind,
    pub start_time_unix_nano: u64,
    pub end_time_unix_nano: u64,
    pub attributes: BTreeMap<String, AttributeValue>,
    pub events: Vec<SpanEvent>,
    pub links: Vec<SpanLink>,
    pub status: SpanStatus,
    pub trace_flags: TraceFlags,
    pub trace_state: String,
    pub resource: ResourceDescriptor,
    pub scope: InstrumentationScope,
    pub dropped_attributes_count: u32,
    pub dropped_events_count: u32,
    pub dropped_links_count: u32,
}

impl SpanData {
    pub fn span_context(&self) -> SpanContext {
        SpanContext::new(
            self.trace_id,
            self.span_id,
            self.trace_flags,
            self.trace_state.clone(),
            false,
        )
    }

    pub const fn duration_ns(&self) -> u64 {
        self.end_time_unix_nano
            .saturating_sub(self.start_time_unix_nano)
    }

    pub fn duration_ms(&self) -> f64 {
        (self.duration_ns() as f64) / 1_000_000.0
    }

    pub fn duration_secs(&self) -> f64 {
        (self.duration_ns() as f64) / 1_000_000_000.0
    }

    /// Project normalized GenAI fields from span attributes.
    pub fn extract_genai_summary(&self) -> GenAiSpanSummary {
        let str_attr = |key: &str| {
            self.attributes
                .get(key)
                .and_then(AttributeValue::as_str)
                .map(str::to_owned)
        };
        let u64_attr = |key: &str| {
            self.attributes
                .get(key)
                .and_then(AttributeValue::as_i64)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0)
        };

        let model = str_attr(GEN_AI_RESPONSE_MODEL).or_else(|| str_attr(GEN_AI_REQUEST_MODEL));
        let usage = GenAiTokenUsage {
            input_tokens: u64_attr(GEN_AI_USAGE_INPUT_TOKENS),
            output_tokens: u64_attr(GEN_AI_USAGE_OUTPUT_TOKENS),
            cache_read_input_tokens: u64_attr(GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS),
            cache_creation_input_tokens: u64_attr(GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS),
            reasoning_tokens: u64_attr(GEN_AI_USAGE_REASONING_TOKENS),
        };

        GenAiSpanSummary {
            system: str_attr(GEN_AI_SYSTEM),
            operation: str_attr(GEN_AI_OPERATION_NAME),
            model,
            tool_name: str_attr(GEN_AI_TOOL_NAME),
            agent_name: str_attr(GEN_AI_AGENT_NAME),
            handoff_from: str_attr(GEN_AI_AGENT_HANDOFF_FROM),
            handoff_to: str_attr(GEN_AI_AGENT_HANDOFF_TO),
            conversation_id: str_attr(GEN_AI_CONVERSATION_ID),
            usage,
        }
    }
}

/// Callback sink notified once when an `ActiveSpan` finishes.
pub type OnSpanEndedFn = Arc<dyn Fn(SpanData) + Send + Sync>;

struct ActiveSpanInner {
    data: SpanData,
    limits: AttributeLimits,
    capture_policy: ContentCapturePolicy,
    recording: bool,
    ended: bool,
    on_end: Option<OnSpanEndedFn>,
}

/// Thread-safe mutable handle to an in-flight OpenTelemetry span.
/// Automatically finishes on `Drop` if `end()` or `end_at()` was not called explicitly.
#[derive(Clone)]
pub struct ActiveSpan {
    context: SpanContext,
    inner: Arc<Mutex<ActiveSpanInner>>,
}

impl std::fmt::Debug for ActiveSpan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveSpan")
            .field("context", &self.context)
            .finish()
    }
}

impl ActiveSpan {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        trace_id: TraceId,
        span_id: SpanId,
        parent_span_id: Option<SpanId>,
        name: impl Into<String>,
        kind: SpanKind,
        start_time_unix_nano: u64,
        trace_flags: TraceFlags,
        trace_state: String,
        resource: ResourceDescriptor,
        scope: InstrumentationScope,
        limits: AttributeLimits,
        capture_policy: ContentCapturePolicy,
        recording: bool,
        on_end: Option<OnSpanEndedFn>,
    ) -> Self {
        let context = SpanContext::new(trace_id, span_id, trace_flags, trace_state.clone(), false);
        let data = SpanData {
            trace_id,
            span_id,
            parent_span_id,
            name: name.into(),
            kind,
            start_time_unix_nano,
            end_time_unix_nano: start_time_unix_nano,
            attributes: BTreeMap::new(),
            events: Vec::new(),
            links: Vec::new(),
            status: SpanStatus::Unset,
            trace_flags,
            trace_state,
            resource,
            scope,
            dropped_attributes_count: 0,
            dropped_events_count: 0,
            dropped_links_count: 0,
        };
        Self {
            context,
            inner: Arc::new(Mutex::new(ActiveSpanInner {
                data,
                limits,
                capture_policy,
                recording,
                ended: false,
                on_end,
            })),
        }
    }

    pub fn span_context(&self) -> &SpanContext {
        &self.context
    }

    pub fn trace_id(&self) -> TraceId {
        self.context.trace_id
    }

    pub fn span_id(&self) -> SpanId {
        self.context.span_id
    }

    pub fn set_attribute(&self, key: impl Into<String>, value: impl Into<AttributeValue>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.recording || guard.ended {
            return;
        }
        let key = key.into();
        let clamped = value.into().clamped(&guard.limits);
        if guard.data.attributes.contains_key(&key)
            || guard.data.attributes.len() < guard.limits.max_attributes
        {
            guard.data.attributes.insert(key, clamped);
        } else {
            guard.data.dropped_attributes_count =
                guard.data.dropped_attributes_count.saturating_add(1);
        }
    }

    pub fn set_attributes<I>(&self, attrs: I)
    where
        I: IntoIterator<Item = (String, AttributeValue)>,
    {
        for (k, v) in attrs {
            self.set_attribute(k, v);
        }
    }

    pub fn update_name(&self, name: impl Into<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.recording && !guard.ended {
            guard.data.name = name.into();
        }
    }

    pub fn add_link(&self, link: SpanLink) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.recording || guard.ended {
            return;
        }
        if guard.data.links.len() < guard.limits.max_links {
            guard.data.links.push(link);
        } else {
            guard.data.dropped_links_count = guard.data.dropped_links_count.saturating_add(1);
        }
    }

    pub fn add_event_at(
        &self,
        name: impl Into<String>,
        timestamp_ns: u64,
        attributes: BTreeMap<String, AttributeValue>,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.recording || guard.ended {
            return;
        }
        if guard.data.events.len() >= guard.limits.max_events {
            guard.data.dropped_events_count = guard.data.dropped_events_count.saturating_add(1);
            return;
        }
        let limits = guard.limits;
        let mut clamped_attrs = BTreeMap::new();
        let mut dropped = 0u32;
        for (k, v) in attributes {
            if clamped_attrs.len() < limits.max_attributes {
                clamped_attrs.insert(k, v.clamped(&limits));
            } else {
                dropped = dropped.saturating_add(1);
            }
        }
        guard.data.events.push(SpanEvent {
            name: name.into(),
            timestamp_unix_nano: timestamp_ns,
            attributes: clamped_attrs,
            dropped_attributes_count: dropped,
        });
    }

    pub fn add_event(
        &self,
        name: impl Into<String>,
        attributes: BTreeMap<String, AttributeValue>,
    ) {
        self.add_event_at(name, now_unix_ns(), attributes);
    }

    /// Record a GenAI prompt/completion message event (`gen_ai.user.message`, `gen_ai.assistant.message`, etc.)
    /// honoring the span's `ContentCapturePolicy`.
    pub fn record_genai_message_event(&self, role: &str, content: &str) {
        let policy = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.capture_policy
        };
        let event_name = match role {
            "system" => EVENT_GEN_AI_SYSTEM_MESSAGE,
            "user" => EVENT_GEN_AI_USER_MESSAGE,
            "assistant" => EVENT_GEN_AI_ASSISTANT_MESSAGE,
            "tool" => EVENT_GEN_AI_TOOL_MESSAGE,
            _ => EVENT_GEN_AI_CHOICE,
        };
        let mut attrs = BTreeMap::new();
        attrs.insert("gen_ai.message.role".to_owned(), AttributeValue::from(role));
        attrs.insert(
            "gen_ai.message.char_len".to_owned(),
            AttributeValue::from(content.chars().count() as u64),
        );
        if let Some(captured) = policy.apply(content) {
            attrs.insert("content".to_owned(), AttributeValue::from(captured));
        }
        self.add_event(event_name, attrs);
    }

    pub fn record_token_usage(&self, usage: &GenAiTokenUsage) {
        let mut map = BTreeMap::new();
        usage.write_attributes(&mut map);
        self.set_attributes(map);
    }

    pub fn set_status_ok(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.recording && !guard.ended && !guard.data.status.is_error() {
            guard.data.status = SpanStatus::Ok;
        }
    }

    pub fn record_error(&self, error_type: &str, error_message: impl Into<String>) {
        let msg = error_message.into();
        self.set_attribute(ERROR_TYPE, error_type);
        let mut ev_attrs = BTreeMap::new();
        ev_attrs.insert(EXCEPTION_TYPE.to_owned(), AttributeValue::from(error_type));
        ev_attrs.insert(
            EXCEPTION_MESSAGE.to_owned(),
            AttributeValue::from(msg.as_str()),
        );
        self.add_event(EVENT_EXCEPTION, ev_attrs);

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.recording && !guard.ended {
            guard.data.status = SpanStatus::Error { message: msg };
        }
    }

    /// Finish the span at an explicit timestamp in Unix nanoseconds, returning the immutable `SpanData`
    /// if this call transitioned the span to ended.
    pub fn end_at(&self, end_time_unix_nano: u64) -> Option<SpanData> {
        let (snapshot, callback) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.ended {
                return None;
            }
            guard.ended = true;
            if !guard.recording {
                return None;
            }
            guard.data.end_time_unix_nano =
                end_time_unix_nano.max(guard.data.start_time_unix_nano);
            (guard.data.clone(), guard.on_end.clone())
        };
        if let Some(cb) = callback {
            cb(snapshot.clone());
        }
        Some(snapshot)
    }

    /// Finish the span at `now_unix_ns()`.
    pub fn end(&self) -> Option<SpanData> {
        self.end_at(now_unix_ns())
    }
}

impl Drop for ActiveSpan {
    fn drop(&mut self) {
        // Only auto-end when the very last clone of this ActiveSpan handle is dropped
        if Arc::strong_count(&self.inner) == 1 {
            let _ = self.end();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::ids::{DeterministicIdGenerator, IdGenerator};

    #[test]
    fn active_span_records_genai_summary_events_and_enforces_limits() {
        let id_gen = DeterministicIdGenerator::new(101);
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);

        let limits = AttributeLimits {
            max_attributes: 8,
            max_string_chars: 16,
            max_array_len: 4,
            max_events: 4,
            max_links: 4,
        };

        let span = ActiveSpan::new(
            id_gen.new_trace_id(),
            id_gen.new_span_id(),
            None,
            "gen_ai.chat gpt-4.1",
            SpanKind::Client,
            1_000_000,
            TraceFlags::SAMPLED,
            String::new(),
            ResourceDescriptor::default(),
            InstrumentationScope::default(),
            limits,
            ContentCapturePolicy::Truncated { max_chars: 10 },
            true,
            Some(Arc::new(move |data| {
                captured_clone.lock().unwrap().push(data);
            })),
        );

        span.set_attribute(GEN_AI_SYSTEM, "openai");
        span.set_attribute(GEN_AI_OPERATION_NAME, "chat");
        span.set_attribute(GEN_AI_REQUEST_MODEL, "gpt-4.1");
        span.record_token_usage(&GenAiTokenUsage::new(500, 125));
        span.record_genai_message_event("user", "Hello world from OpenTelemetry GenAI");
        span.set_status_ok();

        let finished = span.end_at(5_000_000).expect("span ended");
        assert_eq!(finished.duration_ns(), 4_000_000);
        let summary = finished.extract_genai_summary();
        assert_eq!(summary.system.as_deref(), Some("openai"));
        assert_eq!(summary.model.as_deref(), Some("gpt-4.1"));
        assert_eq!(summary.usage.input_tokens, 500);
        assert_eq!(summary.usage.output_tokens, 125);
        assert_eq!(captured.lock().unwrap().len(), 1);
    }
}
