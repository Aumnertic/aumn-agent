//! OTLP/HTTP JSON `/v1/logs` Structured Log Record Encoder & Exporter.
//!
//! Maps structured GenAI prompt/completion/audit events and agent diagnostics to
//! OpenTelemetry `ExportLogsServiceRequest` (`resourceLogs` -> `scopeLogs` -> `logRecords`)
//! correlated automatically with active `TraceId` and `SpanId`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::observability::ids::{SpanContext, SpanId, TraceFlags, TraceId, now_unix_ns};
use crate::observability::otlp_exporter::{encode_any_value, encode_attribute_map};
use crate::observability::semconv::AttributeValue;
use crate::observability::span::{InstrumentationScope, ResourceDescriptor};

/// OpenTelemetry Log `SeverityNumber` tiers per OTel Logs Data Model specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LogSeverity {
    Trace = 1,
    Debug = 5,
    Info = 9,
    Warn = 13,
    Error = 17,
    Fatal = 21,
}

impl LogSeverity {
    pub const fn severity_number(self) -> u8 {
        self as u8
    }

    pub const fn severity_text(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }
}

/// Immutable OpenTelemetry `LogRecord` correlated with trace/span context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OtelLogRecord {
    pub timestamp_unix_nano: u64,
    pub observed_timestamp_unix_nano: u64,
    pub severity: LogSeverity,
    pub body: AttributeValue,
    pub attributes: BTreeMap<String, AttributeValue>,
    pub trace_id: Option<TraceId>,
    pub span_id: Option<SpanId>,
    pub trace_flags: TraceFlags,
    pub event_name: Option<String>,
    pub resource: ResourceDescriptor,
    pub scope: InstrumentationScope,
}

impl OtelLogRecord {
    pub fn new(
        severity: LogSeverity,
        body: impl Into<AttributeValue>,
        span_context: Option<&SpanContext>,
    ) -> Self {
        let now = now_unix_ns();
        let (trace_id, span_id, trace_flags) = match span_context.filter(|c| c.is_valid()) {
            Some(ctx) => (Some(ctx.trace_id), Some(ctx.span_id), ctx.trace_flags),
            None => (None, None, TraceFlags::NONE),
        };
        Self {
            timestamp_unix_nano: now,
            observed_timestamp_unix_nano: now,
            severity,
            body: body.into(),
            attributes: BTreeMap::new(),
            trace_id,
            span_id,
            trace_flags,
            event_name: None,
            resource: ResourceDescriptor::default(),
            scope: InstrumentationScope::default(),
        }
    }

    pub fn with_event_name(mut self, event_name: impl Into<String>) -> Self {
        let name = event_name.into();
        self.attributes
            .insert("event.name".to_owned(), AttributeValue::from(name.as_str()));
        self.event_name = Some(name);
        self
    }

    pub fn with_attribute(
        mut self,
        key: impl Into<String>,
        value: impl Into<AttributeValue>,
    ) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    pub fn with_resource(mut self, resource: ResourceDescriptor) -> Self {
        self.resource = resource;
        self
    }
}

/// Encode a batch of `OtelLogRecord` entries into OTLP/HTTP JSON `ExportLogsServiceRequest`.
pub fn encode_otlp_logs_json(records: &[OtelLogRecord]) -> Value {
    let mut groups: BTreeMap<(String, String, String, String), Vec<&OtelLogRecord>> =
        BTreeMap::new();
    for rec in records {
        let key = (
            rec.resource.service_name.clone(),
            rec.resource.service_version.clone(),
            rec.scope.name.clone(),
            rec.scope.version.clone().unwrap_or_default(),
        );
        groups.entry(key).or_default().push(rec);
    }

    let mut resource_logs = Vec::with_capacity(groups.len());
    for group in groups.values() {
        let first = group[0];
        let log_records: Vec<Value> = group
            .iter()
            .map(|rec| {
                let mut obj = json!({
                    "timeUnixNano": rec.timestamp_unix_nano.to_string(),
                    "observedTimeUnixNano": rec.observed_timestamp_unix_nano.to_string(),
                    "severityNumber": rec.severity.severity_number(),
                    "severityText": rec.severity.severity_text(),
                    "body": encode_any_value(&rec.body),
                    "attributes": encode_attribute_map(&rec.attributes),
                    "flags": u32::from(rec.trace_flags.bits()),
                });
                if let Some(tid) = rec.trace_id.filter(|t| t.is_valid()) {
                    obj["traceId"] = Value::String(tid.to_hex());
                }
                if let Some(sid) = rec.span_id.filter(|s| s.is_valid()) {
                    obj["spanId"] = Value::String(sid.to_hex());
                }
                obj
            })
            .collect();

        resource_logs.push(json!({
            "resource": { "attributes": encode_attribute_map(&first.resource.to_attribute_map()) },
            "scopeLogs": [{
                "scope": {
                    "name": first.scope.name,
                    "version": first.scope.version,
                },
                "logRecords": log_records,
            }]
        }));
    }

    json!({ "resourceLogs": resource_logs })
}

/// Thread-safe OTLP `/v1/logs` buffer and HTTP JSON exporter.
#[derive(Debug, Clone)]
pub struct OtlpLogExporter {
    endpoint: String,
    headers: HeaderMap,
    client: reqwest::Client,
    buffer: Arc<Mutex<Vec<OtelLogRecord>>>,
    max_buffer_records: usize,
}

impl OtlpLogExporter {
    pub fn new(
        base_url: &str,
        custom_headers: &BTreeMap<String, String>,
        timeout_ms: u64,
        max_buffer_records: usize,
    ) -> anyhow::Result<Self> {
        let endpoint = format!("{}/v1/logs", base_url.trim_end_matches('/'));
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (k, v) in custom_headers {
            if k.eq_ignore_ascii_case("authorization") {
                headers.insert(AUTHORIZATION, HeaderValue::from_str(v)?);
            } else {
                headers.insert(HeaderName::from_bytes(k.as_bytes())?, HeaderValue::from_str(v)?);
            }
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms.max(100)))
            .build()?;
        Ok(Self {
            endpoint,
            headers,
            client,
            buffer: Arc::new(Mutex::new(Vec::new())),
            max_buffer_records: max_buffer_records.max(16),
        })
    }

    pub fn emit(&self, record: OtelLogRecord) {
        let mut guard = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= self.max_buffer_records {
            guard.remove(0);
        }
        guard.push(record);
    }

    pub fn buffered_count(&self) -> usize {
        self.buffer.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn drain_buffered(&self) -> Vec<OtelLogRecord> {
        let mut guard = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    pub async fn flush(&self) -> anyhow::Result<usize> {
        let batch = self.drain_buffered();
        if batch.is_empty() {
            return Ok(0);
        }
        let count = batch.len();
        let payload = encode_otlp_logs_json(&batch);
        let resp = self
            .client
            .post(&self.endpoint)
            .headers(self.headers.clone())
            .json(&payload)
            .send()
            .await?;
        if !resp.status().is_success() {
            // Re-queue up to capacity on transient failure
            let mut guard = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
            for rec in batch {
                if guard.len() < self.max_buffer_records {
                    guard.push(rec);
                }
            }
            anyhow::bail!("OTLP /v1/logs export failed with HTTP {}", resp.status());
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::ids::{DeterministicIdGenerator, IdGenerator};

    #[test]
    fn otlp_log_record_encodes_trace_correlation_and_severity() {
        let id_gen = DeterministicIdGenerator::new(11);
        let ctx = SpanContext::new(
            id_gen.new_trace_id(),
            id_gen.new_span_id(),
            TraceFlags::SAMPLED,
            String::new(),
            false,
        );
        let rec = OtelLogRecord::new(LogSeverity::Warn, "rate limit approaching", Some(&ctx))
            .with_event_name("gen_ai.finops.quota_warn")
            .with_attribute("quota.utilization", 0.87);

        let payload = encode_otlp_logs_json(&[rec]);
        let item = &payload["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
        assert_eq!(item["severityNumber"].as_u64(), Some(13));
        assert_eq!(item["traceId"].as_str(), Some(ctx.trace_id.to_hex().as_str()));
    }
}
