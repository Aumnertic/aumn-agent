use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use futures::StreamExt;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::warn;

use crate::config::HubConfig;

#[derive(Debug, thiserror::Error)]
#[error("aumn-hub {path} returned {status}: {body}")]
struct HubHttpError {
    status: reqwest::StatusCode,
    path: String,
    body: String,
}

impl HubHttpError {
    fn new(status: reqwest::StatusCode, path: &str, body: &[u8]) -> Self {
        Self {
            status,
            path: path.to_owned(),
            body: String::from_utf8_lossy(body).into_owned(),
        }
    }
}

pub(crate) fn hub_status(error: &anyhow::Error) -> Option<reqwest::StatusCode> {
    error.downcast_ref::<HubHttpError>().map(|err| err.status)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxEvent {
    pub id: i64,
    pub source: String,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default = "default_unknown")]
    pub chat_type: String,
    #[serde(default)]
    pub conversation_title: Option<String>,
    #[serde(default)]
    pub sender_id: Option<String>,
    #[serde(default)]
    pub sender_name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    pub body: String,
    #[serde(default)]
    pub occurred_at_ms: Option<i64>,
    pub received_at_ms: i64,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub meta_json: serde_json::Value,
}

fn default_unknown() -> String {
    "unknown".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: String,
    #[serde(default)]
    pub ics_uid: String,
    pub source: String,
    #[serde(default)]
    pub external_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default = "default_general")]
    pub category: String,
    #[serde(default = "default_span")]
    pub event_kind: String,
    #[serde(default)]
    pub all_day: bool,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default = "default_tz")]
    pub timezone: String,
    #[serde(default)]
    pub rrule: Option<String>,
    pub status: String,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub source_inbox_id: Option<i64>,
    #[serde(default)]
    pub reminders_minutes: Vec<i64>,
    #[serde(default = "default_agent")]
    pub created_by: String,
    #[serde(default = "default_version")]
    pub version: i64,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

fn default_general() -> String {
    "general".to_string()
}
fn default_span() -> String {
    "span".to_string()
}
fn default_tz() -> String {
    "Asia/Shanghai".to_string()
}
fn default_priority() -> i64 {
    2
}
fn default_agent() -> String {
    "agent".to_string()
}
fn default_version() -> i64 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposalCalendarRequest {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default = "default_general")]
    pub category: String,
    #[serde(default = "default_span")]
    pub event_kind: String,
    #[serde(default)]
    pub all_day: bool,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    #[serde(default = "default_tz")]
    pub timezone: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_inbox_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectCalendarRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default = "default_general")]
    pub category: String,
    #[serde(default = "default_span")]
    pub event_kind: String,
    #[serde(default)]
    pub all_day: bool,
    pub start_at_ms: i64,
    pub end_at_ms: i64,
    #[serde(default = "default_tz")]
    pub timezone: String,
    #[serde(default)]
    pub reminders_minutes: Vec<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PatchCalendarRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    // Missing leaves the location alone; JSON null explicitly clears it.
    #[serde(
        default,
        deserialize_with = "deserialize_location",
        skip_serializing_if = "Option::is_none"
    )]
    pub location: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl PatchCalendarRequest {
    /// An interrupted conditional write can only account for the very next revision.
    /// Compare the full event, including untouched fields, except for the Hub write timestamp.
    pub(crate) fn produced(&self, before: &CalendarEvent, current: &CalendarEvent) -> bool {
        if before.version.checked_add(1) != Some(current.version) {
            return false;
        }
        let mut expected = before.clone();
        if let Some(value) = &self.title {
            expected.title.clone_from(value);
        }
        if let Some(value) = &self.description {
            expected.description.clone_from(value);
        }
        if let Some(value) = &self.location {
            expected.location.clone_from(value);
        }
        if let Some(value) = self.start_at_ms {
            expected.start_at_ms = value;
        }
        if let Some(value) = self.end_at_ms {
            expected.end_at_ms = value;
        }
        if let Some(value) = &self.status {
            expected.status.clone_from(value);
        }
        expected.version = current.version;
        expected.updated_at_ms = current.updated_at_ms;
        &expected == current
    }
}

fn deserialize_location<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(de).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsumerCursor {
    pub consumer_id: String,
    pub last_event_id: i64,
    #[serde(default)]
    pub latest_inbox_id: i64,
}

#[derive(Debug, Clone)]
pub enum HubStreamFrame {
    Inbox(Box<InboxEvent>),
    CaughtUp { last_event_id: i64 },
    Ping,
}

#[derive(Debug, Deserialize)]
struct EventsListEnvelope {
    #[serde(default)]
    events: Vec<CalendarEvent>,
    #[serde(default)]
    items: Vec<CalendarEvent>,
}

#[derive(Debug, Deserialize)]
struct InboxListEnvelope {
    #[serde(default)]
    events: Vec<InboxEvent>,
    #[serde(default)]
    items: Vec<InboxEvent>,
}

/// Dual-mode `aumn-hub` client: prefers Unix Domain Socket (`/run/aumn-hub/hubd.sock`)
/// when present on the host, seamlessly falling back to `http_base_url` in local dev.
#[derive(Clone)]
pub struct HubClient {
    uds_path: Option<PathBuf>,
    http_base_url: String,
    token: Option<String>,
    idempotency_key: Option<String>,
    http: reqwest::Client,
}

const HUB_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

impl HubClient {
    pub fn new(cfg: &HubConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(HUB_REQUEST_TIMEOUT)
            .build()
            .unwrap_or_default();
        Self {
            uds_path: cfg.uds_path.clone(),
            http_base_url: cfg.http_base_url.trim_end_matches('/').to_string(),
            token: cfg.token.clone(),
            idempotency_key: None,
            http,
        }
    }

    pub(crate) fn with_write_key(&self, key: &str) -> Self {
        Self {
            idempotency_key: Some(key.into()),
            ..self.clone()
        }
    }

    fn active_uds(&self) -> Option<&PathBuf> {
        self.uds_path.as_ref().filter(|p| p.exists())
    }

    async fn request_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<T> {
        let raw = self.request_bytes(method, path_and_query, body).await?;
        serde_json::from_slice::<T>(&raw)
            .with_context(|| format!("failed to decode JSON from aumn-hub {path_and_query}"))
    }

    async fn request_bytes(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<Bytes> {
        let payload = match body {
            Some(v) => Bytes::from(serde_json::to_vec(v)?),
            None => Bytes::new(),
        };

        #[cfg(unix)]
        if let Some(sock_path) = self.active_uds() {
            return tokio::time::timeout(
                HUB_REQUEST_TIMEOUT,
                self.request_uds_bytes(sock_path, method, path_and_query, payload),
            )
            .await
            .with_context(|| format!("aumn-hub UDS request timed out at {path_and_query}"))?;
        }

        let url = format!("{}{}", self.http_base_url, path_and_query);
        let mut req = self.http.request(method.clone(), &url);
        if method != Method::GET
            && let Some(key) = &self.idempotency_key
        {
            req = req.header("Idempotency-Key", key);
        }
        if let Some(tok) = &self.token {
            req = req.bearer_auth(tok);
        }
        if !payload.is_empty() {
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(payload);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("failed HTTP call to aumn-hub {url}"))?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        if !status.is_success() {
            return Err(HubHttpError::new(status, path_and_query, &bytes).into());
        }
        Ok(bytes)
    }

    #[cfg(unix)]
    async fn request_uds_bytes(
        &self,
        sock_path: &PathBuf,
        method: Method,
        path_and_query: &str,
        payload: Bytes,
    ) -> Result<Bytes> {
        let stream = tokio::net::UnixStream::connect(sock_path)
            .await
            .with_context(|| format!("failed to connect UDS {}", sock_path.display()))?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;

        let hyper_method = hyper::Method::from_bytes(method.as_str().as_bytes())?;
        let mut builder = Request::builder()
            .method(hyper_method)
            .uri(path_and_query)
            .header("Host", "localhost");
        if let Some(tok) = &self.token {
            builder = builder.header("Authorization", format!("Bearer {tok}"));
        }
        if method != Method::GET
            && let Some(key) = &self.idempotency_key
        {
            builder = builder.header("Idempotency-Key", key);
        }
        if !payload.is_empty() {
            builder = builder.header("Content-Type", "application/json");
        }
        let req = builder.body(Full::new(payload))?;
        let read_response = async {
            let resp = sender.send_request(req).await?;
            let status = resp.status();
            let body = resp.into_body().collect().await?.to_bytes();
            if !status.is_success() {
                return Err(HubHttpError::new(status, path_and_query, &body).into());
            }
            Ok(body)
        };
        // Drive the single-use connection in this request. Dropping a timed-out
        // request also drops its socket, even if the peer never finishes its body.
        tokio::pin!(read_response);
        tokio::select! {
            biased;
            response = &mut read_response => response,
            closed = conn => { closed?; read_response.await }
        }
    }

    // ---- Health & Inbox ----

    pub async fn healthz(&self) -> Result<bool> {
        let _ = self.request_bytes(Method::GET, "/healthz", None).await?;
        Ok(true)
    }

    pub async fn search_inbox(
        &self,
        query: Option<&str>,
        source: Option<&str>,
        conversation_id: Option<&str>,
        after_id: Option<i64>,
        to_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<InboxEvent>> {
        let mut params = vec![format!("limit={limit}")];
        if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
            params.push(format!("q={}", url_encode(q)));
        }
        if let Some(src) = source.filter(|s| !s.trim().is_empty()) {
            params.push(format!("source={}", url_encode(src)));
        }
        if let Some(cid) = conversation_id.filter(|s| !s.trim().is_empty()) {
            params.push(format!("conversation_id={}", url_encode(cid)));
        }
        if let Some(aid) = after_id {
            params.push(format!("after_id={aid}"));
        }
        if let Some(tid) = to_id {
            params.push(format!("to_id={tid}"));
        }
        let path = format!("/v1/inbox?{}", params.join("&"));
        let val: serde_json::Value = self.request_json(Method::GET, &path, None).await?;
        parse_inbox_list(val)
    }

    pub async fn inbox_context(
        &self,
        source: &str,
        conversation_id: &str,
        around_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<InboxEvent>> {
        let mut params = vec![
            format!("source={}", url_encode(source)),
            format!("conversation_id={}", url_encode(conversation_id)),
            format!("limit={limit}"),
        ];
        if let Some(id) = around_id {
            params.push(format!("around_id={id}"));
        }
        let path = format!("/v1/internal/inbox/context?{}", params.join("&"));
        let val: serde_json::Value = self.request_json(Method::GET, &path, None).await?;
        parse_inbox_list(val)
    }

    pub async fn patch_conversation_policy(
        &self,
        source: &str,
        conversation_id: &str,
        policy: Option<&str>,
        alias: Option<&str>,
    ) -> Result<serde_json::Value> {
        let mut body = serde_json::Map::new();
        if let Some(p) = policy {
            body.insert(
                "policy".to_string(),
                serde_json::Value::String(p.to_string()),
            );
        }
        if let Some(a) = alias {
            body.insert(
                "alias".to_string(),
                serde_json::Value::String(a.to_string()),
            );
        }
        let path = format!(
            "/v1/conversations/{}/{}",
            url_encode(source),
            url_encode(conversation_id)
        );
        self.request_json(Method::PATCH, &path, Some(&serde_json::Value::Object(body)))
            .await
    }

    // ---- Consumer Cursors ----

    pub async fn get_cursor(&self, consumer_id: &str) -> Result<ConsumerCursor> {
        let path = format!("/v1/internal/consumers/{}", url_encode(consumer_id));
        self.request_json(Method::GET, &path, None).await
    }

    pub async fn ack_cursor(&self, consumer_id: &str, last_event_id: i64) -> Result<()> {
        let path = format!("/v1/internal/consumers/{}/ack", url_encode(consumer_id));
        let body = serde_json::json!({ "last_event_id": last_event_id });
        let _: serde_json::Value = self.request_json(Method::POST, &path, Some(&body)).await?;
        Ok(())
    }

    pub async fn rewind_cursor(&self, consumer_id: &str, last_event_id: i64) -> Result<()> {
        let path = format!("/v1/internal/consumers/{}/cursor", url_encode(consumer_id));
        let body = serde_json::json!({
            "last_event_id": last_event_id,
            "rewind": true
        });
        let _: serde_json::Value = self.request_json(Method::PUT, &path, Some(&body)).await?;
        Ok(())
    }

    // ---- Calendar Operations ----

    pub async fn list_calendar_events(
        &self,
        from_ms: i64,
        to_ms: i64,
        statuses: Option<&[&str]>,
    ) -> Result<Vec<CalendarEvent>> {
        let mut params = vec![format!("from_ms={from_ms}"), format!("to_ms={to_ms}")];
        if let Some(st) = statuses
            && !st.is_empty()
        {
            params.push(format!("status={}", url_encode(&st.join(","))));
        }
        let path = format!("/v1/calendar/events?{}", params.join("&"));
        let val: serde_json::Value = self.request_json(Method::GET, &path, None).await?;
        parse_calendar_list(val)
    }

    pub async fn get_calendar_event(&self, event_id: &str) -> Result<CalendarEvent> {
        let path = format!("/v1/calendar/events/{}", url_encode(event_id));
        let val: serde_json::Value = self.request_json(Method::GET, &path, None).await?;
        parse_single_calendar_event(val)
    }

    pub async fn propose_calendar_event(
        &self,
        proposal: &ProposalCalendarRequest,
    ) -> Result<CalendarEvent> {
        let body = serde_json::to_value(proposal)?;
        let val: serde_json::Value = self
            .request_json(Method::POST, "/v1/internal/calendar/proposals", Some(&body))
            .await?;
        parse_single_calendar_event(val)
    }

    pub async fn create_direct_calendar_event(
        &self,
        req: &DirectCalendarRequest,
    ) -> Result<CalendarEvent> {
        let body = serde_json::to_value(req)?;
        let val: serde_json::Value = self
            .request_json(Method::POST, "/v1/internal/calendar/direct", Some(&body))
            .await?;
        parse_single_calendar_event(val)
    }

    pub async fn patch_calendar_event(
        &self,
        event_id: &str,
        patch: &PatchCalendarRequest,
    ) -> Result<CalendarEvent> {
        let path = format!("/v1/calendar/events/{}", url_encode(event_id));
        let body = serde_json::to_value(patch)?;
        let val: serde_json::Value = self.request_json(Method::PATCH, &path, Some(&body)).await?;
        parse_single_calendar_event(val)
    }

    pub async fn confirm_calendar_event(
        &self,
        event_id: &str,
        version: Option<i64>,
    ) -> Result<CalendarEvent> {
        self.transition_calendar_event(event_id, "confirm", version)
            .await
    }

    pub async fn dismiss_calendar_event(
        &self,
        event_id: &str,
        version: Option<i64>,
    ) -> Result<CalendarEvent> {
        self.transition_calendar_event(event_id, "dismiss", version)
            .await
    }

    pub async fn cancel_calendar_event(
        &self,
        event_id: &str,
        version: Option<i64>,
    ) -> Result<CalendarEvent> {
        self.transition_calendar_event(event_id, "cancel", version)
            .await
    }

    pub async fn restore_calendar_event(&self, event_id: &str) -> Result<CalendarEvent> {
        self.transition_calendar_event(event_id, "restore", None)
            .await
    }

    pub(crate) async fn transition_calendar_event(
        &self,
        event_id: &str,
        action: &str,
        version: Option<i64>,
    ) -> Result<CalendarEvent> {
        let path = format!("/v1/calendar/events/{}/{action}", url_encode(event_id));
        let body = match version {
            Some(v) => serde_json::json!({ "version": v }),
            None => serde_json::json!({}),
        };
        let val: serde_json::Value = self.request_json(Method::POST, &path, Some(&body)).await?;
        parse_single_calendar_event(val)
    }

    // ---- Unidirectional SSE Stream (/v1/internal/stream) ----

    pub async fn open_sse_stream(
        &self,
        consumer_id: &str,
        batch_size: usize,
        from_id: Option<i64>,
        ephemeral: bool,
    ) -> Result<mpsc::Receiver<Result<HubStreamFrame>>> {
        let mut params = vec![
            format!("consumer={}", url_encode(consumer_id)),
            format!("batch={batch_size}"),
        ];
        if let Some(fid) = from_id {
            params.push(format!("from_id={fid}"));
        }
        if ephemeral {
            params.push("ephemeral=1".to_string());
        }
        let path = format!("/v1/internal/stream?{}", params.join("&"));

        #[cfg(unix)]
        if let Some(sock_path) = self.active_uds() {
            return self.open_uds_sse_stream(sock_path.clone(), path).await;
        }

        self.open_http_sse_stream(path).await
    }

    async fn open_http_sse_stream(
        &self,
        path_and_query: String,
    ) -> Result<mpsc::Receiver<Result<HubStreamFrame>>> {
        let url = format!("{}{}", self.http_base_url, path_and_query);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let mut req = client
            .get(&url)
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if let Some(tok) = &self.token {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("failed to open SSE stream {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("SSE stream {url} rejected ({status}): {body}");
        }

        let (tx, rx) = mpsc::channel(256);
        let mut byte_stream = resp.bytes_stream();
        tokio::spawn(async move {
            let mut parser = SseFrameParser::default();
            while let Some(chunk_res) = byte_stream.next().await {
                match chunk_res {
                    Ok(bytes) => {
                        for frame in parser.push_bytes(&bytes) {
                            if tx.send(Ok(frame)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(anyhow!("SSE stream read error: {err}"))).await;
                        return;
                    }
                }
            }
        });
        Ok(rx)
    }

    #[cfg(unix)]
    async fn open_uds_sse_stream(
        &self,
        sock_path: PathBuf,
        path_and_query: String,
    ) -> Result<mpsc::Receiver<Result<HubStreamFrame>>> {
        let stream = tokio::net::UnixStream::connect(&sock_path)
            .await
            .with_context(|| format!("failed to connect UDS SSE {}", sock_path.display()))?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
        tokio::spawn(async move {
            if let Err(err) = conn.await {
                warn!(?err, "UDS SSE connection terminated");
            }
        });

        let mut builder = Request::builder()
            .method("GET")
            .uri(&path_and_query)
            .header("Host", "localhost")
            .header("Accept", "text/event-stream");
        if let Some(tok) = &self.token {
            builder = builder.header("Authorization", format!("Bearer {tok}"));
        }
        let req = builder.body(Full::new(Bytes::new()))?;
        let resp = sender.send_request(req).await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.into_body().collect().await?.to_bytes();
            bail!(
                "UDS SSE {path_and_query} rejected ({status}): {}",
                String::from_utf8_lossy(&body)
            );
        }

        let (tx, rx) = mpsc::channel(256);
        let mut body = resp.into_body();
        tokio::spawn(async move {
            let mut parser = SseFrameParser::default();
            while let Some(frame_res) = body.frame().await {
                match frame_res {
                    Ok(frame) => {
                        if let Ok(data) = frame.into_data() {
                            for sse_frame in parser.push_bytes(&data) {
                                if tx.send(Ok(sse_frame)).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(anyhow!("UDS SSE frame error: {err}"))).await;
                        return;
                    }
                }
            }
        });
        Ok(rx)
    }
}

#[derive(Default)]
pub struct SseFrameParser {
    /// Raw byte buffer so multi-byte UTF-8 codepoints (e.g. Chinese characters) split across
    /// arbitrary TCP/UDS chunks are never corrupted before `\n` line framing completes.
    buffer: Vec<u8>,
    event_type: Option<String>,
    data_lines: Vec<String>,
}

impl SseFrameParser {
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<HubStreamFrame> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();

        while let Some(newline_pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let mut raw_line: Vec<u8> = self.buffer.drain(..=newline_pos).collect();
            if raw_line.last() == Some(&b'\n') {
                raw_line.pop();
            }
            if raw_line.last() == Some(&b'\r') {
                raw_line.pop();
            }
            let line = String::from_utf8_lossy(&raw_line);

            if line.is_empty() {
                if let Some(frame) = self.finish_event() {
                    out.push(frame);
                }
                continue;
            }
            if line.starts_with(':') {
                out.push(HubStreamFrame::Ping);
                continue;
            }
            if let Some(rest) = line.strip_prefix("event:") {
                self.event_type = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("data:") {
                let trimmed = rest.strip_prefix(' ').unwrap_or(rest);
                self.data_lines.push(trimmed.to_string());
            }
        }
        out
    }

    fn finish_event(&mut self) -> Option<HubStreamFrame> {
        let event_name = self
            .event_type
            .take()
            .unwrap_or_else(|| "message".to_string());
        if self.data_lines.is_empty() {
            return None;
        }
        let payload = std::mem::take(&mut self.data_lines).join("\n");
        match event_name.as_str() {
            "inbox" | "message" => serde_json::from_str::<InboxEvent>(&payload)
                .ok()
                .map(|ev| HubStreamFrame::Inbox(Box::new(ev))),
            "caught_up" => {
                let last_id = serde_json::from_str::<serde_json::Value>(&payload)
                    .ok()
                    .and_then(|v| v.get("last_event_id")?.as_i64())
                    .unwrap_or(0);
                Some(HubStreamFrame::CaughtUp {
                    last_event_id: last_id,
                })
            }
            "ping" | "keepalive" => Some(HubStreamFrame::Ping),
            _ => None,
        }
    }
}

fn parse_inbox_list(val: serde_json::Value) -> Result<Vec<InboxEvent>> {
    if val.is_array() {
        return Ok(serde_json::from_value(val)?);
    }
    let env: InboxListEnvelope = serde_json::from_value(val)?;
    Ok(if !env.events.is_empty() {
        env.events
    } else {
        env.items
    })
}

fn parse_calendar_list(val: serde_json::Value) -> Result<Vec<CalendarEvent>> {
    if val.is_array() {
        return Ok(serde_json::from_value(val)?);
    }
    let env: EventsListEnvelope = serde_json::from_value(val)?;
    Ok(if !env.events.is_empty() {
        env.events
    } else {
        env.items
    })
}

fn parse_single_calendar_event(val: serde_json::Value) -> Result<CalendarEvent> {
    if let Some(ev_val) = val.get("event").cloned()
        && !ev_val.is_null()
    {
        return serde_json::from_value(ev_val)
            .context("invalid nested CalendarEvent payload from aumn-hub");
    }
    serde_json::from_value(val).context("invalid CalendarEvent payload from aumn-hub")
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
