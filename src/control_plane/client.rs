//! Typed Async Rust Control-Plane HTTP/1.1 & Server-Sent Events Companion Client.
//!
//! Built directly on `tokio::net::TcpStream` with zero external daemon dependencies,
//! supporting fixed & chunked HTTP/1.1 response decoding, RFC 9457 `ProblemDetails`
//! error unpacking, bearer & cookie+CSRF session state, and live `EventSource`
//! WHATWG frame streaming with `Last-Event-ID` resumption.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedReadHalf;

use crate::control_plane::approvals::{ApprovalInboxStats, ApprovalRequestRecord};
use crate::control_plane::config_editor::UnifiedDiffResult;
use crate::control_plane::error::{
    ControlPlaneError, CpResult, ErrorCode, HttpStatus, ProblemDetails,
};
use crate::control_plane::extract::{AccessRole, ApiEnvelope, PaginatedEnvelope};
use crate::control_plane::http::{Headers, HttpMethod, percent_encode};
use crate::control_plane::memory_graph::{KnowledgeSubgraph, MemoryEdgeRecord, MemoryNodeRecord};
use crate::control_plane::openapi::OpenApiDocument;
use crate::control_plane::schedules::{ScheduleDryRunResponse, ScheduleRecord};
use crate::control_plane::security::{CSRF_HEADER_NAME, SESSION_COOKIE_NAME};
use crate::control_plane::sessions::{AgentTurnRecord, ChatMessageRecord, ChatSessionRecord};
use crate::control_plane::storage::MissionControlOverview;
use crate::control_plane::tasks::{BackgroundTaskRecord, TaskQueueSummary};
use crate::control_plane::traces_finops::{TraceSpanRecord, TraceWaterfallReport};

/// Authentication credentials held by `ControlPlaneClient`.
#[derive(Debug, Clone, Default)]
pub struct ClientCredentials {
    pub bearer_token: Option<String>,
    pub session_cookie: Option<String>,
    pub csrf_token: Option<String>,
}

/// Decoded Server-Sent Event frame yielded by `SseClientStream`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSseFrame {
    pub id: Option<u64>,
    pub event_type: String,
    pub data: String,
    pub retry_ms: Option<u64>,
}

impl ParsedSseFrame {
    pub fn decode_json<T: DeserializeOwned>(&self) -> CpResult<T> {
        serde_json::from_str::<T>(&self.data).map_err(ControlPlaneError::from)
    }
}

/// Live async `text/event-stream` reader connected to a Control Plane `/api/v1/events` endpoint.
pub struct SseClientStream {
    reader: BufReader<OwnedReadHalf>,
    last_event_id: Option<u64>,
    read_timeout: Duration,
}

impl SseClientStream {
    pub fn last_event_id(&self) -> Option<u64> {
        self.last_event_id
    }

    /// Reads the next complete SSE event block (skipping `: keepalive` comment frames).
    pub async fn next_event(&mut self) -> CpResult<Option<ParsedSseFrame>> {
        let mut cur_id: Option<u64> = None;
        let mut cur_event = String::new();
        let mut cur_retry: Option<u64> = None;
        let mut data_lines: Vec<String> = Vec::new();

        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(self.read_timeout, self.reader.read_line(&mut line))
                .await
                .map_err(|_| ControlPlaneError::timeout("SSE client stream read timed out"))?
                .map_err(ControlPlaneError::from)?;

            if n == 0 {
                if data_lines.is_empty() && cur_event.is_empty() {
                    return Ok(None);
                }
                break;
            }

            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if data_lines.is_empty() && cur_event.is_empty() && cur_id.is_none() {
                    continue;
                }
                break;
            }
            if trimmed.starts_with(':') {
                continue;
            }

            let (field, raw_val) = match trimmed.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (trimmed, ""),
            };
            match field {
                "id" => {
                    if let Ok(parsed) = raw_val.trim().parse::<u64>() {
                        cur_id = Some(parsed);
                        self.last_event_id = Some(parsed);
                    }
                }
                "event" => {
                    cur_event = raw_val.to_string();
                }
                "retry" => {
                    cur_retry = raw_val.trim().parse::<u64>().ok();
                }
                "data" => {
                    data_lines.push(raw_val.to_string());
                }
                _ => {}
            }
        }

        let event_type = if cur_event.is_empty() {
            "message".to_string()
        } else {
            cur_event
        };
        Ok(Some(ParsedSseFrame {
            id: cur_id,
            event_type,
            data: data_lines.join("\n"),
            retry_ms: cur_retry,
        }))
    }
}

/// Typed async HTTP/1.1 & SSE client for the Local Mission Control & Studio server.
#[derive(Clone)]
pub struct ControlPlaneClient {
    addr: SocketAddr,
    host_header: String,
    request_timeout: Duration,
    credentials: Arc<RwLock<ClientCredentials>>,
}

impl std::fmt::Debug for ControlPlaneClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlPlaneClient")
            .field("addr", &self.addr)
            .field("host_header", &self.host_header)
            .finish()
    }
}

impl ControlPlaneClient {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            host_header: addr.to_string(),
            request_timeout: Duration::from_secs(15),
            credentials: Arc::new(RwLock::new(ClientCredentials::default())),
        }
    }

    pub fn from_base_url(url: &str) -> CpResult<Self> {
        let stripped = url
            .trim()
            .strip_prefix("http://")
            .unwrap_or(url.trim())
            .trim_end_matches('/');
        let host_port = stripped.split('/').next().unwrap_or(stripped);
        let normalized = if let Some(port) = host_port.strip_prefix("localhost:") {
            format!("127.0.0.1:{port}")
        } else {
            host_port.to_string()
        };
        let addr: SocketAddr = normalized.parse().map_err(|_| {
            ControlPlaneError::bad_request(format!(
                "invalid Control Plane socket address `{url}` (expected http://127.0.0.1:<port>)"
            ))
        })?;
        Ok(Self::new(addr))
    }

    pub fn with_bearer_token(self, token: impl Into<String>) -> Self {
        if let Ok(mut guard) = self.credentials.write() {
            guard.bearer_token = Some(token.into());
        }
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn set_session_credentials(
        &self,
        bearer_or_cookie: Option<String>,
        csrf_token: Option<String>,
    ) {
        if let Ok(mut guard) = self.credentials.write() {
            guard.bearer_token = bearer_or_cookie.clone();
            guard.session_cookie = bearer_or_cookie;
            guard.csrf_token = csrf_token;
        }
    }

    // -------------------------------------------------------------------------
    // Core System, Auth & OpenAPI Client Operations
    // -------------------------------------------------------------------------

    pub async fn health(&self) -> CpResult<Value> {
        self.request_envelope(HttpMethod::Get, "/api/v1/health", Option::<&()>::None)
            .await
    }

    pub async fn readiness(&self) -> CpResult<Value> {
        self.request_envelope(HttpMethod::Get, "/api/v1/ready", Option::<&()>::None)
            .await
    }

    pub async fn overview(&self) -> CpResult<MissionControlOverview> {
        self.request_envelope(HttpMethod::Get, "/api/v1/overview", Option::<&()>::None)
            .await
    }

    pub async fn metrics(&self) -> CpResult<Value> {
        self.request_envelope(HttpMethod::Get, "/api/v1/metrics", Option::<&()>::None)
            .await
    }

    pub async fn openapi_document(&self) -> CpResult<OpenApiDocument> {
        let (_, _, bytes) = self
            .send_raw(HttpMethod::Get, "/api/v1/openapi.json", None)
            .await?;
        serde_json::from_slice(&bytes).map_err(ControlPlaneError::from)
    }

    pub async fn issue_session(
        &self,
        subject: &str,
        role: AccessRole,
        scopes: Vec<String>,
        ttl_secs: Option<u64>,
    ) -> CpResult<Value> {
        let body = json!({
            "subject": subject,
            "role": role,
            "scopes": scopes,
            "ttl_secs": ttl_secs,
        });
        let data: Value = self
            .request_envelope(HttpMethod::Post, "/api/v1/auth/session", Some(&body))
            .await?;
        if let (Some(tok), Some(csrf)) = (
            data.get("token").and_then(Value::as_str),
            data.get("csrf_token").and_then(Value::as_str),
        ) {
            self.set_session_credentials(Some(tok.to_string()), Some(csrf.to_string()));
        }
        Ok(data)
    }

    pub async fn whoami(&self) -> CpResult<Value> {
        self.request_envelope(HttpMethod::Get, "/api/v1/auth/whoami", Option::<&()>::None)
            .await
    }

    pub async fn logout(&self) -> CpResult<Value> {
        let res = self
            .request_envelope(HttpMethod::Post, "/api/v1/auth/logout", Option::<&()>::None)
            .await?;
        self.set_session_credentials(None, None);
        Ok(res)
    }

    // -------------------------------------------------------------------------
    // Chat Sessions & Live Turn Streaming Operations
    // -------------------------------------------------------------------------

    pub async fn list_sessions(
        &self,
        status: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> CpResult<PaginatedEnvelope<ChatSessionRecord>> {
        let mut qs = vec![format!("limit={}", limit.clamp(1, 100))];
        if let Some(st) = status {
            qs.push(format!("status={}", percent_encode(st)));
        }
        if let Some(q) = query {
            qs.push(format!("q={}", percent_encode(q)));
        }
        let target = format!("/api/v1/sessions?{}", qs.join("&"));
        self.request_paginated(&target).await
    }

    pub async fn create_session(
        &self,
        title: &str,
        model_id: Option<&str>,
        initial_user_message: Option<&str>,
    ) -> CpResult<ChatSessionRecord> {
        let payload = json!({
            "title": title,
            "model_id": model_id,
            "initial_user_message": initial_user_message,
        });
        self.request_envelope(HttpMethod::Post, "/api/v1/sessions", Some(&payload))
            .await
    }

    pub async fn get_session_bundle(&self, session_id: &str) -> CpResult<Value> {
        let path = format!("/api/v1/sessions/{}", percent_encode(session_id));
        self.request_envelope(HttpMethod::Get, &path, Option::<&()>::None)
            .await
    }

    pub async fn list_session_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> CpResult<PaginatedEnvelope<ChatMessageRecord>> {
        let path = format!(
            "/api/v1/sessions/{}/messages?limit={}",
            percent_encode(session_id),
            limit.clamp(1, 200)
        );
        self.request_paginated(&path).await
    }

    pub async fn start_turn(
        &self,
        session_id: &str,
        prompt: &str,
    ) -> CpResult<AgentTurnRecord> {
        let path = format!("/api/v1/sessions/{}/turns", percent_encode(session_id));
        self.request_envelope(HttpMethod::Post, &path, Some(&json!({ "prompt": prompt })))
            .await
    }

    pub async fn emit_turn_step(
        &self,
        session_id: &str,
        turn_id: &str,
        step_body: &Value,
    ) -> CpResult<AgentTurnRecord> {
        let path = format!(
            "/api/v1/sessions/{}/turns/{}/step",
            percent_encode(session_id),
            percent_encode(turn_id)
        );
        self.request_envelope(HttpMethod::Post, &path, Some(step_body))
            .await
    }

    // -------------------------------------------------------------------------
    // Background Tasks, Schedules & Human-in-the-Loop Approvals
    // -------------------------------------------------------------------------

    pub async fn list_tasks(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> CpResult<PaginatedEnvelope<BackgroundTaskRecord>> {
        let mut qs = vec![format!("limit={}", limit.clamp(1, 100))];
        if let Some(st) = status {
            qs.push(format!("status={}", percent_encode(st)));
        }
        self.request_paginated(&format!("/api/v1/tasks?{}", qs.join("&")))
            .await
    }

    pub async fn enqueue_task(
        &self,
        kind: &str,
        title: &str,
        priority: i64,
        depends_on_task_id: Option<&str>,
    ) -> CpResult<BackgroundTaskRecord> {
        let body = json!({
            "kind": kind,
            "title": title,
            "priority": priority,
            "depends_on_task_id": depends_on_task_id,
        });
        self.request_envelope(HttpMethod::Post, "/api/v1/tasks", Some(&body))
            .await
    }

    pub async fn task_summary(&self) -> CpResult<TaskQueueSummary> {
        self.request_envelope(HttpMethod::Get, "/api/v1/tasks/summary", Option::<&()>::None)
            .await
    }

    pub async fn cancel_task(&self, task_id: &str) -> CpResult<BackgroundTaskRecord> {
        let path = format!("/api/v1/tasks/{}/cancel", percent_encode(task_id));
        self.request_envelope(HttpMethod::Post, &path, Option::<&()>::None)
            .await
    }

    pub async fn list_schedules(
        &self,
        enabled_only: Option<bool>,
    ) -> CpResult<PaginatedEnvelope<ScheduleRecord>> {
        let target = match enabled_only {
            Some(flag) => format!("/api/v1/schedules?enabled={flag}"),
            None => "/api/v1/schedules".to_string(),
        };
        self.request_paginated(&target).await
    }

    pub async fn create_schedule(
        &self,
        name: &str,
        cron_expr: &str,
        timezone: &str,
        prompt: &str,
    ) -> CpResult<ScheduleRecord> {
        let body = json!({
            "name": name,
            "cron_expr": cron_expr,
            "timezone": timezone,
            "prompt": prompt,
        });
        self.request_envelope(HttpMethod::Post, "/api/v1/schedules", Some(&body))
            .await
    }

    pub async fn dry_run_schedule(
        &self,
        cron_expr: &str,
        timezone: &str,
        count: usize,
    ) -> CpResult<ScheduleDryRunResponse> {
        let body = json!({
            "cron_expr": cron_expr,
            "timezone": timezone,
            "count": count,
        });
        self.request_envelope(HttpMethod::Post, "/api/v1/schedules/dry-run", Some(&body))
            .await
    }

    pub async fn list_approvals(
        &self,
        status: Option<&str>,
        risk_level: Option<&str>,
    ) -> CpResult<PaginatedEnvelope<ApprovalRequestRecord>> {
        let mut qs = vec!["limit=50".to_string()];
        if let Some(st) = status {
            qs.push(format!("status={}", percent_encode(st)));
        }
        if let Some(risk) = risk_level {
            qs.push(format!("risk_level={}", percent_encode(risk)));
        }
        self.request_paginated(&format!("/api/v1/approvals?{}", qs.join("&")))
            .await
    }

    pub async fn approval_stats(&self) -> CpResult<ApprovalInboxStats> {
        self.request_envelope(
            HttpMethod::Get,
            "/api/v1/approvals/stats",
            Option::<&()>::None,
        )
        .await
    }

    pub async fn decide_approval(
        &self,
        approval_id: &str,
        action: &str,
        reason: Option<&str>,
        modified_arguments: Option<Value>,
    ) -> CpResult<ApprovalRequestRecord> {
        let path = format!("/api/v1/approvals/{}/decide", percent_encode(approval_id));
        let body = json!({
            "action": action,
            "reason": reason,
            "modified_arguments": modified_arguments,
        });
        self.request_envelope(HttpMethod::Post, &path, Some(&body))
            .await
    }

    // -------------------------------------------------------------------------
    // Studio Inspector: Memory Graph, Trace Waterfalls, FinOps & TOML Config
    // -------------------------------------------------------------------------

    pub async fn upsert_memory_node(
        &self,
        namespace: &str,
        kind: &str,
        label: &str,
        content: &str,
        importance: f64,
    ) -> CpResult<MemoryNodeRecord> {
        let body = json!({
            "namespace": namespace,
            "kind": kind,
            "label": label,
            "content": content,
            "importance": importance,
        });
        self.request_envelope(HttpMethod::Post, "/api/v1/studio/memory/nodes", Some(&body))
            .await
    }

    pub async fn create_memory_edge(
        &self,
        source_id: &str,
        target_id: &str,
        relation: &str,
        weight: f64,
    ) -> CpResult<MemoryEdgeRecord> {
        let body = json!({
            "source_id": source_id,
            "target_id": target_id,
            "relation": relation,
            "weight": weight,
        });
        self.request_envelope(HttpMethod::Post, "/api/v1/studio/memory/edges", Some(&body))
            .await
    }

    pub async fn search_memory(&self, query: &str, limit: usize) -> CpResult<Value> {
        let path = format!(
            "/api/v1/studio/memory/search?q={}&limit={}",
            percent_encode(query),
            limit.clamp(1, 100)
        );
        self.request_envelope(HttpMethod::Get, &path, Option::<&()>::None)
            .await
    }

    pub async fn knowledge_subgraph(
        &self,
        namespace: &str,
        focus_id: Option<&str>,
        hops: usize,
    ) -> CpResult<KnowledgeSubgraph> {
        let mut path = format!(
            "/api/v1/studio/memory/subgraph?namespace={}&hops={}",
            percent_encode(namespace),
            hops.clamp(1, 4)
        );
        if let Some(f) = focus_id {
            path.push_str(&format!("&focus_id={}", percent_encode(f)));
        }
        self.request_envelope(HttpMethod::Get, &path, Option::<&()>::None)
            .await
    }

    pub async fn ingest_trace_span(&self, span_payload: &Value) -> CpResult<TraceSpanRecord> {
        self.request_envelope(
            HttpMethod::Post,
            "/api/v1/studio/traces/spans",
            Some(span_payload),
        )
        .await
    }

    pub async fn get_trace_waterfall(&self, trace_id: &str) -> CpResult<TraceWaterfallReport> {
        let path = format!("/api/v1/studio/traces/{}", percent_encode(trace_id));
        self.request_envelope(HttpMethod::Get, &path, Option::<&()>::None)
            .await
    }

    pub async fn finops_summary(&self, window_hours: u64) -> CpResult<Value> {
        let path = format!("/api/v1/studio/finops/summary?window_hours={window_hours}");
        self.request_envelope(HttpMethod::Get, &path, Option::<&()>::None)
            .await
    }

    pub async fn get_active_toml(&self) -> CpResult<Value> {
        self.request_envelope(
            HttpMethod::Get,
            "/api/v1/studio/config/toml",
            Option::<&()>::None,
        )
        .await
    }

    pub async fn preview_toml_diff(&self, proposed_toml: &str) -> CpResult<UnifiedDiffResult> {
        self.request_envelope(
            HttpMethod::Post,
            "/api/v1/studio/config/diff",
            Some(&json!({ "proposed_toml": proposed_toml })),
        )
        .await
    }

    /// Opens a live Server-Sent Events subscription over a dedicated TCP socket.
    pub async fn subscribe_sse(
        &self,
        topics_csv: Option<&str>,
        last_event_id: Option<u64>,
    ) -> CpResult<SseClientStream> {
        let stream = tokio::time::timeout(self.request_timeout, TcpStream::connect(self.addr))
            .await
            .map_err(|_| ControlPlaneError::timeout("SSE TCP connect timed out"))?
            .map_err(ControlPlaneError::from)?;
        let _ = stream.set_nodelay(true);
        let (read_half, mut write_half) = stream.into_split();

        let target = match topics_csv {
            Some(t) if !t.trim().is_empty() => {
                format!("/api/v1/events?topics={}", percent_encode(t.trim()))
            }
            _ => "/api/v1/events".to_string(),
        };

        let mut req_head = format!(
            "GET {target} HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n",
            self.host_header
        );
        if let Some(last_id) = last_event_id {
            req_head.push_str(&format!("Last-Event-ID: {last_id}\r\n"));
        }
        self.append_auth_headers_raw(&mut req_head, false);
        req_head.push_str("\r\n");

        write_half
            .write_all(req_head.as_bytes())
            .await
            .map_err(ControlPlaneError::from)?;
        write_half.flush().await.map_err(ControlPlaneError::from)?;

        let mut reader = BufReader::new(read_half);
        let (status, headers) = read_response_status_and_headers(&mut reader).await?;
        if !status.is_success() {
            let err_bytes = read_response_body_bytes(&mut reader, &headers).await?;
            return Err(unpack_error_response(status, &err_bytes));
        }

        Ok(SseClientStream {
            reader,
            last_event_id,
            read_timeout: self.request_timeout,
        })
    }

    // -------------------------------------------------------------------------
    // Internal Pure-Tokio HTTP/1.1 Wire Transport
    // -------------------------------------------------------------------------

    async fn request_envelope<B: Serialize, T: DeserializeOwned>(
        &self,
        method: HttpMethod,
        target: &str,
        body: Option<&B>,
    ) -> CpResult<T> {
        let payload = match body {
            Some(b) => Some(Bytes::from(serde_json::to_vec(b)?)),
            None => None,
        };
        let (_, _, bytes) = self.send_raw(method, target, payload).await?;
        let env: ApiEnvelope<T> = serde_json::from_slice(&bytes)?;
        Ok(env.data)
    }

    async fn request_paginated<T: DeserializeOwned>(
        &self,
        target: &str,
    ) -> CpResult<PaginatedEnvelope<T>> {
        let (_, _, bytes) = self.send_raw(HttpMethod::Get, target, None).await?;
        serde_json::from_slice(&bytes).map_err(ControlPlaneError::from)
    }

    fn append_auth_headers_raw(&self, wire: &mut String, is_mutation: bool) {
        let Ok(creds) = self.credentials.read() else {
            return;
        };
        if let Some(ref bearer) = creds.bearer_token {
            wire.push_str(&format!("Authorization: Bearer {bearer}\r\n"));
        } else if let Some(ref cookie_tok) = creds.session_cookie {
            wire.push_str(&format!("Cookie: {SESSION_COOKIE_NAME}={cookie_tok}\r\n"));
        }
        if is_mutation {
            wire.push_str(&format!("Origin: http://{}\r\n", self.host_header));
            if let Some(ref csrf) = creds.csrf_token {
                wire.push_str(&format!("{CSRF_HEADER_NAME}: {csrf}\r\n"));
            }
        }
    }

    pub async fn send_raw(
        &self,
        method: HttpMethod,
        target: &str,
        json_body: Option<Bytes>,
    ) -> CpResult<(HttpStatus, Headers, Bytes)> {
        let fut = async {
            let stream = TcpStream::connect(self.addr).await?;
            let _ = stream.set_nodelay(true);
            let (read_half, mut write_half) = stream.into_split();

            let mut head = format!(
                "{} {target} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json, */*\r\n",
                method.as_str(),
                self.host_header
            );
            self.append_auth_headers_raw(&mut head, method.requires_csrf_protection());
            if let Some(ref payload) = json_body {
                head.push_str("Content-Type: application/json; charset=utf-8\r\n");
                head.push_str(&format!("Content-Length: {}\r\n", payload.len()));
            }
            head.push_str("\r\n");

            write_half.write_all(head.as_bytes()).await?;
            if let Some(ref payload) = json_body {
                write_half.write_all(payload).await?;
            }
            write_half.flush().await?;

            let mut reader = BufReader::new(read_half);
            let (status, headers) = read_response_status_and_headers(&mut reader).await?;
            let body = if method == HttpMethod::Head || !status.allows_body() {
                Bytes::new()
            } else {
                read_response_body_bytes(&mut reader, &headers).await?
            };

            if !status.is_success() && !status.is_redirection() {
                return Err(unpack_error_response(status, &body));
            }
            Ok((status, headers, body))
        };

        tokio::time::timeout(self.request_timeout, fut)
            .await
            .map_err(|_| ControlPlaneError::timeout(format!("HTTP {} {target} timed out", method)))?
    }
}

async fn read_response_status_and_headers(
    reader: &mut BufReader<OwnedReadHalf>,
) -> CpResult<(HttpStatus, Headers)> {
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line).await?;
    if n == 0 {
        return Err(ControlPlaneError::upstream_closed());
    }
    let mut parts = status_line.trim().split_ascii_whitespace();
    let _ver = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    let code = code_str
        .parse::<u16>()
        .ok()
        .and_then(HttpStatus::from_u16)
        .ok_or_else(|| {
            ControlPlaneError::internal(format!("malformed upstream HTTP status `{status_line}`"))
        })?;

    let mut headers = Headers::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.append(k.trim(), v.trim());
        }
    }
    Ok((code, headers))
}

async fn read_response_body_bytes(
    reader: &mut BufReader<OwnedReadHalf>,
    headers: &Headers,
) -> CpResult<Bytes> {
    if headers.is_chunked() {
        let mut out = BytesMut::new();
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line).await?;
            let hex_tok = size_line
                .trim()
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            let sz = usize::from_str_radix(hex_tok, 16).map_err(|_| {
                ControlPlaneError::internal("invalid chunked response length from server")
            })?;
            if sz == 0 {
                break;
            }
            let start = out.len();
            out.resize(start + sz, 0);
            reader.read_exact(&mut out[start..]).await?;
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).await?;
        }
        return Ok(out.freeze());
    }

    if let Ok(Some(len)) = headers.content_length() {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await?;
        return Ok(Bytes::from(buf));
    }

    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).await?;
    Ok(Bytes::from(rest))
}

fn unpack_error_response(status: HttpStatus, body: &[u8]) -> ControlPlaneError {
    if let Ok(problem) = serde_json::from_slice::<ProblemDetails>(body) {
        let mut err = ControlPlaneError::new(problem.error_code, problem.detail).with_status(status);
        err.violations = problem.violations;
        err.retry_after_secs = problem.retry_after_secs;
        return err;
    }
    let text = String::from_utf8_lossy(body).trim().to_string();
    ControlPlaneError::new(
        ErrorCode::UpstreamError,
        if text.is_empty() {
            status.to_string()
        } else {
            text
        },
    )
    .with_status(status)
}

impl ControlPlaneError {
    fn upstream_closed() -> Self {
        Self::new(
            ErrorCode::UpstreamError,
            "control plane socket closed before HTTP status line",
        )
    }
}
