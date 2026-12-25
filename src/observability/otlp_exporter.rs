//! Async Batching OTLP/HTTP JSON Exporter (`/v1/traces` and `/v1/metrics`).
//!
//! Implements the OpenTelemetry Protocol (OTLP) v1.3+ Protobuf-JSON wire mapping
//! (lowercase hex `traceId`/`spanId`, stringified uint64 nanosecond timestamps,
//! grouped `resourceSpans` / `resourceMetrics`) with ready-made presets for
//! **Langfuse**, **Arize Phoenix**, and **Jaeger / OTel Collector**, exponential
//! backoff retry with `Retry-After` parsing, bounded queue backpressure, and
//! self-telemetry counters.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::observability::collector::SpanProcessor;
use crate::observability::metrics::{MetricLabels, MetricsSnapshot};
use crate::observability::semconv::AttributeValue;
use crate::observability::span::SpanData;

/// Self-telemetry counters tracking OTLP exporter health and backpressure.
#[derive(Debug, Default)]
pub struct OtlpExporterStats {
    pub spans_enqueued: AtomicU64,
    pub spans_exported: AtomicU64,
    pub spans_dropped_queue_full: AtomicU64,
    pub spans_failed: AtomicU64,
    pub export_requests: AtomicU64,
    pub retry_attempts: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OtlpExporterStatsSnapshot {
    pub spans_enqueued: u64,
    pub spans_exported: u64,
    pub spans_dropped_queue_full: u64,
    pub spans_failed: u64,
    pub export_requests: u64,
    pub retry_attempts: u64,
}

impl OtlpExporterStats {
    pub fn snapshot(&self) -> OtlpExporterStatsSnapshot {
        OtlpExporterStatsSnapshot {
            spans_enqueued: self.spans_enqueued.load(Ordering::Relaxed),
            spans_exported: self.spans_exported.load(Ordering::Relaxed),
            spans_dropped_queue_full: self.spans_dropped_queue_full.load(Ordering::Relaxed),
            spans_failed: self.spans_failed.load(Ordering::Relaxed),
            export_requests: self.export_requests.load(Ordering::Relaxed),
            retry_attempts: self.retry_attempts.load(Ordering::Relaxed),
        }
    }
}

/// Configuration and backend presets for OTLP/HTTP JSON export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtlpExporterConfig {
    pub traces_endpoint: String,
    pub metrics_endpoint: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub max_queue_size: usize,
    pub max_export_batch_size: usize,
    pub scheduled_delay_ms: u64,
    pub export_timeout_ms: u64,
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
}

impl Default for OtlpExporterConfig {
    fn default() -> Self {
        Self::jaeger("http://127.0.0.1:4318")
    }
}

impl OtlpExporterConfig {
    /// Jaeger / standard OpenTelemetry Collector OTLP/HTTP endpoint (`<base>/v1/traces`, `<base>/v1/metrics`).
    pub fn jaeger(base_url: &str) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            traces_endpoint: format!("{base}/v1/traces"),
            metrics_endpoint: Some(format!("{base}/v1/metrics")),
            headers: BTreeMap::new(),
            max_queue_size: 2048,
            max_export_batch_size: 256,
            scheduled_delay_ms: 1000,
            export_timeout_ms: 10_000,
            max_retries: 3,
            initial_backoff_ms: 200,
        }
    }

    /// Langfuse OTLP ingestion preset (`<host>/api/public/otel/v1/traces` with Basic Auth `pk:sk`).
    pub fn langfuse(host: &str, public_key: &str, secret_key: &str) -> Self {
        let base = host.trim_end_matches('/');
        let basic = BASE64_STANDARD.encode(format!("{public_key}:{secret_key}"));
        let mut cfg = Self::jaeger(base);
        cfg.traces_endpoint = format!("{base}/api/public/otel/v1/traces");
        cfg.metrics_endpoint = None;
        cfg.headers
            .insert("authorization".to_owned(), format!("Basic {basic}"));
        cfg
    }

    /// Arize Phoenix OTLP/HTTP JSON ingestion preset (`<host>/v1/traces` with optional Bearer API key).
    pub fn phoenix(host: &str, api_key: Option<&str>) -> Self {
        let mut cfg = Self::jaeger(host);
        if let Some(token) = api_key.filter(|s| !s.is_empty()) {
            cfg.headers
                .insert("authorization".to_owned(), format!("Bearer {token}"));
            cfg.headers
                .insert("api_key".to_owned(), token.to_owned());
        }
        cfg
    }
}

/// Serialize a batch of `SpanData` into an OTLP/HTTP JSON `ExportTraceServiceRequest` (`resourceSpans`).
pub fn encode_otlp_traces_json(spans: &[SpanData]) -> Value {
    // Group spans by `(service_name, service_version, scope_name, scope_version)`
    let mut groups: BTreeMap<(String, String, String, String), Vec<&SpanData>> = BTreeMap::new();
    for span in spans {
        let key = (
            span.resource.service_name.clone(),
            span.resource.service_version.clone(),
            span.scope.name.clone(),
            span.scope.version.clone().unwrap_or_default(),
        );
        groups.entry(key).or_default().push(span);
    }

    let mut resource_spans = Vec::with_capacity(groups.len());
    for group in groups.values() {
        let first = group[0];
        let res_attrs = encode_attribute_map(&first.resource.to_attribute_map());
        let otlp_spans: Vec<Value> = group.iter().map(|s| encode_single_span(s)).collect();
        let mut scope_obj = json!({ "name": first.scope.name });
        if let Some(ref ver) = first.scope.version {
            scope_obj["version"] = Value::String(ver.clone());
        }
        let mut scope_span_entry = json!({
            "scope": scope_obj,
            "spans": otlp_spans,
        });
        if let Some(ref schema_url) = first.scope.schema_url {
            scope_span_entry["schemaUrl"] = Value::String(schema_url.clone());
        }
        resource_spans.push(json!({
            "resource": { "attributes": res_attrs },
            "scopeSpans": [scope_span_entry],
        }));
    }

    json!({ "resourceSpans": resource_spans })
}

fn encode_single_span(span: &SpanData) -> Value {
    let events: Vec<Value> = span
        .events
        .iter()
        .map(|ev| {
            json!({
                "timeUnixNano": ev.timestamp_unix_nano.to_string(),
                "name": ev.name,
                "attributes": encode_attribute_map(&ev.attributes),
                "droppedAttributesCount": ev.dropped_attributes_count,
            })
        })
        .collect();

    let links: Vec<Value> = span
        .links
        .iter()
        .map(|lnk| {
            json!({
                "traceId": lnk.target_context.trace_id.to_hex(),
                "spanId": lnk.target_context.span_id.to_hex(),
                "traceState": lnk.target_context.trace_state_header,
                "flags": u32::from(lnk.target_context.trace_flags.bits()),
                "attributes": encode_attribute_map(&lnk.attributes),
                "droppedAttributesCount": lnk.dropped_attributes_count,
            })
        })
        .collect();

    let mut status = json!({ "code": span.status.to_otlp_code() });
    if let Some(msg) = span.status.message() {
        status["message"] = Value::String(msg.to_owned());
    }

    let mut obj = json!({
        "traceId": span.trace_id.to_hex(),
        "spanId": span.span_id.to_hex(),
        "traceState": span.trace_state,
        "name": span.name,
        "kind": span.kind.to_otlp_code(),
        "startTimeUnixNano": span.start_time_unix_nano.to_string(),
        "endTimeUnixNano": span.end_time_unix_nano.to_string(),
        "attributes": encode_attribute_map(&span.attributes),
        "droppedAttributesCount": span.dropped_attributes_count,
        "events": events,
        "droppedEventsCount": span.dropped_events_count,
        "links": links,
        "droppedLinksCount": span.dropped_links_count,
        "status": status,
        "flags": u32::from(span.trace_flags.bits()),
    });
    if let Some(parent_id) = span.parent_span_id.filter(|p| p.is_valid()) {
        obj["parentSpanId"] = Value::String(parent_id.to_hex());
    }
    obj
}

/// Serialize a `MetricsSnapshot` into an OTLP/HTTP JSON `ExportMetricsServiceRequest` (`resourceMetrics`).
pub fn encode_otlp_metrics_json(snapshot: &MetricsSnapshot) -> Value {
    let mut metrics = Vec::new();
    let start_ns = snapshot.start_time_unix_nano.to_string();
    let now_ns = snapshot.timestamp_unix_nano.to_string();

    for c in &snapshot.counters {
        if c.points.is_empty() {
            continue;
        }
        let data_points: Vec<Value> = c
            .points
            .iter()
            .map(|(labels, val)| {
                json!({
                    "attributes": encode_metric_labels(labels),
                    "startTimeUnixNano": start_ns,
                    "timeUnixNano": now_ns,
                    "asInt": val.to_string(),
                })
            })
            .collect();
        metrics.push(json!({
            "name": c.name,
            "description": c.description,
            "unit": c.unit,
            "sum": {
                "dataPoints": data_points,
                "aggregationTemporality": 2,
                "isMonotonic": true,
            }
        }));
    }

    for g in &snapshot.gauges {
        if g.points.is_empty() {
            continue;
        }
        let data_points: Vec<Value> = g
            .points
            .iter()
            .map(|(labels, val)| {
                json!({
                    "attributes": encode_metric_labels(labels),
                    "timeUnixNano": now_ns,
                    "asInt": val.to_string(),
                })
            })
            .collect();
        metrics.push(json!({
            "name": g.name,
            "description": g.description,
            "unit": g.unit,
            "gauge": { "dataPoints": data_points }
        }));
    }

    for h in &snapshot.histograms {
        if h.points.is_empty() {
            continue;
        }
        let data_points: Vec<Value> = h
            .points
            .iter()
            .map(|(labels, pt)| {
                let bucket_counts: Vec<String> =
                    pt.bucket_counts.iter().map(u64::to_string).collect();
                json!({
                    "attributes": encode_metric_labels(labels),
                    "startTimeUnixNano": start_ns,
                    "timeUnixNano": now_ns,
                    "count": pt.count.to_string(),
                    "sum": pt.sum,
                    "min": if pt.min.is_finite() { json!(pt.min) } else { Value::Null },
                    "max": if pt.max.is_finite() { json!(pt.max) } else { Value::Null },
                    "bucketCounts": bucket_counts,
                    "explicitBounds": pt.explicit_bounds,
                })
            })
            .collect();
        metrics.push(json!({
            "name": h.name,
            "description": h.description,
            "unit": h.unit,
            "histogram": {
                "dataPoints": data_points,
                "aggregationTemporality": 2,
            }
        }));
    }

    json!({
        "resourceMetrics": [{
            "resource": { "attributes": encode_attribute_map(&snapshot.resource.to_attribute_map()) },
            "scopeMetrics": [{
                "scope": {
                    "name": snapshot.scope.name,
                    "version": snapshot.scope.version,
                },
                "metrics": metrics,
            }]
        }]
    })
}

fn encode_metric_labels(labels: &MetricLabels) -> Vec<Value> {
    labels
        .iter()
        .map(|(k, v)| json!({ "key": k, "value": { "stringValue": v } }))
        .collect()
}

pub fn encode_attribute_map(attrs: &BTreeMap<String, AttributeValue>) -> Vec<Value> {
    attrs
        .iter()
        .map(|(k, v)| json!({ "key": k, "value": encode_any_value(v) }))
        .collect()
}

pub fn encode_any_value(val: &AttributeValue) -> Value {
    match val {
        AttributeValue::String(s) => json!({ "stringValue": s }),
        AttributeValue::Bool(b) => json!({ "boolValue": b }),
        AttributeValue::I64(n) => json!({ "intValue": n.to_string() }),
        AttributeValue::F64(f) => json!({ "doubleValue": f }),
        AttributeValue::StringArray(arr) => json!({
            "arrayValue": { "values": arr.iter().map(|s| json!({"stringValue": s})).collect::<Vec<_>>() }
        }),
        AttributeValue::BoolArray(arr) => json!({
            "arrayValue": { "values": arr.iter().map(|b| json!({"boolValue": b})).collect::<Vec<_>>() }
        }),
        AttributeValue::I64Array(arr) => json!({
            "arrayValue": { "values": arr.iter().map(|n| json!({"intValue": n.to_string()})).collect::<Vec<_>>() }
        }),
        AttributeValue::F64Array(arr) => json!({
            "arrayValue": { "values": arr.iter().map(|f| json!({"doubleValue": f})).collect::<Vec<_>>() }
        }),
    }
}

/// Direct HTTP client transporting OTLP JSON batches with retry & `Retry-After` handling.
#[derive(Clone)]
pub struct OtlpHttpClient {
    config: OtlpExporterConfig,
    client: reqwest::Client,
    default_headers: HeaderMap,
    stats: Arc<OtlpExporterStats>,
}

impl fmt::Debug for OtlpHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtlpHttpClient")
            .field("traces_endpoint", &self.config.traces_endpoint)
            .finish()
    }
}

impl OtlpHttpClient {
    pub fn new(config: OtlpExporterConfig) -> anyhow::Result<Self> {
        let mut default_headers = HeaderMap::new();
        default_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (k, v) in &config.headers {
            if k.eq_ignore_ascii_case("authorization") {
                default_headers.insert(AUTHORIZATION, HeaderValue::from_str(v)?);
            } else {
                let name = HeaderName::from_bytes(k.as_bytes())?;
                default_headers.insert(name, HeaderValue::from_str(v)?);
            }
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(config.export_timeout_ms))
            .build()?;
        Ok(Self {
            config,
            client,
            default_headers,
            stats: Arc::new(OtlpExporterStats::default()),
        })
    }

    pub fn stats(&self) -> &Arc<OtlpExporterStats> {
        &self.stats
    }

    pub async fn export_spans(&self, spans: &[SpanData]) -> anyhow::Result<()> {
        if spans.is_empty() {
            return Ok(());
        }
        let payload = encode_otlp_traces_json(spans);
        let res = self
            .post_json_with_retry(&self.config.traces_endpoint, &payload)
            .await;
        match res {
            Ok(()) => {
                self.stats
                    .spans_exported
                    .fetch_add(spans.len() as u64, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => {
                self.stats
                    .spans_failed
                    .fetch_add(spans.len() as u64, Ordering::Relaxed);
                Err(err)
            }
        }
    }

    pub async fn export_metrics(&self, snapshot: &MetricsSnapshot) -> anyhow::Result<()> {
        let Some(ref endpoint) = self.config.metrics_endpoint else {
            return Ok(());
        };
        let payload = encode_otlp_metrics_json(snapshot);
        self.post_json_with_retry(endpoint, &payload).await
    }

    async fn post_json_with_retry(&self, url: &str, payload: &Value) -> anyhow::Result<()> {
        let body = serde_json::to_vec(payload)?;
        let mut attempt = 0u32;
        loop {
            self.stats.export_requests.fetch_add(1, Ordering::Relaxed);
            let send_res = self
                .client
                .post(url)
                .headers(self.default_headers.clone())
                .body(body.clone())
                .send()
                .await;

            match send_res {
                Ok(resp) if resp.status().is_success() => return Ok(()),
                Ok(resp) => {
                    let status = resp.status();
                    let retryable =
                        matches!(status.as_u16(), 429 | 502 | 503 | 504);
                    if !retryable || attempt >= self.config.max_retries {
                        anyhow::bail!("OTLP HTTP export failed with status {status}");
                    }
                    let retry_after_ms = resp
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(|secs| secs.saturating_mul(1000));
                    let backoff_ms = retry_after_ms.unwrap_or_else(|| {
                        self.config
                            .initial_backoff_ms
                            .saturating_mul(1u64 << attempt.min(6))
                    });
                    attempt += 1;
                    self.stats.retry_attempts.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                }
                Err(err) => {
                    if attempt >= self.config.max_retries {
                        return Err(err.into());
                    }
                    let backoff_ms = self
                        .config
                        .initial_backoff_ms
                        .saturating_mul(1u64 << attempt.min(6));
                    attempt += 1;
                    self.stats.retry_attempts.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                }
            }
        }
    }
}

enum WorkerCommand {
    Enqueue(SpanData),
    Flush(oneshot::Sender<anyhow::Result<()>>),
    Shutdown(oneshot::Sender<anyhow::Result<()>>),
}

/// Async background batching OTLP/HTTP JSON exporter implementing `SpanProcessor`.
#[derive(Clone)]
pub struct BatchOtlpExporter {
    tx: mpsc::Sender<WorkerCommand>,
    stats: Arc<OtlpExporterStats>,
}

impl fmt::Debug for BatchOtlpExporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchOtlpExporter")
            .field("stats", &self.stats.snapshot())
            .finish()
    }
}

impl BatchOtlpExporter {
    /// Spawn an async batching OTLP exporter worker on the active Tokio runtime.
    pub fn spawn(config: OtlpExporterConfig) -> anyhow::Result<Self> {
        let queue_cap = config.max_queue_size.max(16);
        let batch_size = config.max_export_batch_size.max(1);
        let interval_ms = config.scheduled_delay_ms.max(50);
        let http = OtlpHttpClient::new(config)?;
        let stats = Arc::clone(http.stats());
        let (tx, mut rx) = mpsc::channel::<WorkerCommand>(queue_cap);

        tokio::spawn(async move {
            let mut buffer: Vec<SpanData> = Vec::with_capacity(batch_size);
            let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    maybe_cmd = rx.recv() => {
                        match maybe_cmd {
                            Some(WorkerCommand::Enqueue(span)) => {
                                buffer.push(span);
                                if buffer.len() >= batch_size {
                                    let batch = std::mem::replace(&mut buffer, Vec::with_capacity(batch_size));
                                    let _ = http.export_spans(&batch).await;
                                }
                            }
                            Some(WorkerCommand::Flush(ack)) => {
                                let res = if buffer.is_empty() {
                                    Ok(())
                                } else {
                                    let batch = std::mem::take(&mut buffer);
                                    http.export_spans(&batch).await
                                };
                                let _ = ack.send(res);
                            }
                            Some(WorkerCommand::Shutdown(ack)) => {
                                while let Ok(WorkerCommand::Enqueue(span)) = rx.try_recv() {
                                    buffer.push(span);
                                }
                                let res = if buffer.is_empty() {
                                    Ok(())
                                } else {
                                    http.export_spans(&buffer).await
                                };
                                let _ = ack.send(res);
                                break;
                            }
                            None => {
                                if !buffer.is_empty() {
                                    let _ = http.export_spans(&buffer).await;
                                }
                                break;
                            }
                        }
                    }
                    _ = ticker.tick() => {
                        if !buffer.is_empty() {
                            let batch = std::mem::replace(&mut buffer, Vec::with_capacity(batch_size));
                            let _ = http.export_spans(&batch).await;
                        }
                    }
                }
            }
        });

        Ok(Self { tx, stats })
    }

    pub fn enqueue(&self, span: SpanData) {
        if !span.trace_flags.is_sampled() {
            return;
        }
        match self.tx.try_send(WorkerCommand::Enqueue(span)) {
            Ok(()) => {
                self.stats.spans_enqueued.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.stats
                    .spans_dropped_queue_full
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub async fn flush_async(&self) -> anyhow::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WorkerCommand::Flush(tx))
            .await
            .map_err(|_| anyhow::anyhow!("OTLP batch exporter worker stopped"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("OTLP flush acknowledgement dropped"))?
    }

    pub async fn shutdown_async(&self) -> anyhow::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WorkerCommand::Shutdown(tx))
            .await
            .map_err(|_| anyhow::anyhow!("OTLP batch exporter worker stopped"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("OTLP shutdown acknowledgement dropped"))?
    }

    pub fn stats_snapshot(&self) -> OtlpExporterStatsSnapshot {
        self.stats.snapshot()
    }
}

impl SpanProcessor for BatchOtlpExporter {
    fn on_end(&self, span: &SpanData) {
        self.enqueue(span.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::State, routing::post};
    use std::sync::Mutex;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{ChatSpanAttributes, GenAiSystem, GenAiTokenUsage};

    #[tokio::test]
    async fn batch_otlp_exporter_delivers_valid_otlp_json_to_http_collector() {
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let state = Arc::clone(&received);
        let app = Router::new()
            .route(
                "/v1/traces",
                post(|State(store): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    store.lock().unwrap().push(body);
                    axum::http::StatusCode::OK
                }),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OtlpExporterConfig::phoenix(&format!("http://{addr}"), Some("phx-secret"));
        let exporter = Arc::new(BatchOtlpExporter::spawn(cfg).unwrap());

        let collector = TraceCollector::default();
        collector.add_processor(exporter.clone());

        let mut chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-sonnet-4");
        chat.usage = Some(GenAiTokenUsage::new(400, 120));
        let span = collector.start_chat_span(None, &chat);
        let expected_tid = span.trace_id().to_hex();
        span.end();

        exporter.flush_async().await.unwrap();
        let payloads = received.lock().unwrap();
        assert_eq!(payloads.len(), 1);
        let otlp_span = &payloads[0]["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(otlp_span["traceId"].as_str(), Some(expected_tid.as_str()));
        assert_eq!(exporter.stats_snapshot().spans_exported, 1);
        exporter.shutdown_async().await.unwrap();
    }
}
