//! MCP 2025/2026 Streamable HTTP + Server-Sent Events (SSE) Transport.
//! Implements `POST /mcp` (JSON or streaming `text/event-stream`), `GET /mcp`
//! (persistent SSE notification/sampling channel with `Last-Event-ID` replay),
//! `DELETE /mcp` (session termination), and `Origin`/Bearer security guards.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::mcp_hub::HubResult;
use crate::mcp_hub::protocol::{
    InboundWireFrame, JsonRpcError, JsonRpcResponse, ParsedWirePayload, parse_wire_payload,
};
use crate::mcp_hub::server::McpServerHost;
use crate::mcp_hub::server::progress_cancel::ServerOutboundPacket;

/// Configuration for the Streamable HTTP + SSE MCP server listener.
#[derive(Debug, Clone)]
pub struct HttpSseTransportConfig {
    pub bind_addr: SocketAddr,
    pub endpoint_path: String,
    pub allowed_origins: Vec<String>,
    pub bearer_token: Option<String>,
    pub max_body_bytes: usize,
    pub sse_replay_capacity: usize,
    pub keepalive_interval_ms: u64,
}

impl Default for HttpSseTransportConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            endpoint_path: "/mcp".to_owned(),
            allowed_origins: Vec::new(),
            bearer_token: None,
            max_body_bytes: 4 * 1024 * 1024,
            sse_replay_capacity: 256,
            keepalive_interval_ms: 15_000,
        }
    }
}

#[derive(Debug, Clone)]
struct SequencedSseEvent {
    seq: u64,
    event_name: String,
    data: String,
}

impl SequencedSseEvent {
    fn format_sse(&self) -> String {
        let mut frame = format!("id: {}\nevent: {}\n", self.seq, self.event_name);
        for line in self.data.lines() {
            frame.push_str("data: ");
            frame.push_str(line);
            frame.push('\n');
        }
        frame.push('\n');
        frame
    }
}

struct SessionSseHub {
    next_seq: StdMutex<u64>,
    replay: StdMutex<VecDeque<SequencedSseEvent>>,
    capacity: usize,
    live_tx: broadcast::Sender<SequencedSseEvent>,
}

impl SessionSseHub {
    fn new(capacity: usize) -> Arc<Self> {
        let (live_tx, _) = broadcast::channel(capacity.max(32));
        Arc::new(Self {
            next_seq: StdMutex::new(1),
            replay: StdMutex::new(VecDeque::with_capacity(capacity.max(16))),
            capacity: capacity.max(16),
            live_tx,
        })
    }

    fn publish(&self, event_name: &str, data: String) -> SequencedSseEvent {
        let seq = {
            let mut g = self
                .next_seq
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let current = *g;
            *g += 1;
            current
        };
        let ev = SequencedSseEvent {
            seq,
            event_name: event_name.to_owned(),
            data,
        };
        {
            let mut buf = self
                .replay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if buf.len() >= self.capacity {
                buf.pop_front();
            }
            buf.push_back(ev.clone());
        }
        let _ = self.live_tx.send(ev.clone());
        ev
    }

    fn replay_after(&self, last_id: u64) -> Vec<SequencedSseEvent> {
        self.replay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|ev| ev.seq > last_id)
            .cloned()
            .collect()
    }
}

#[derive(Debug)]
struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

/// Running Streamable HTTP + SSE server handle exposing the bound address.
pub struct RunningHttpSseServer {
    local_addr: SocketAddr,
    shutdown: CancellationToken,
    join_handle: tokio::task::JoinHandle<()>,
}

impl RunningHttpSseServer {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn shutdown(self) {
        self.shutdown.cancel();
        let _ = self.join_handle.await;
    }
}

/// Binds a `TcpListener` and starts serving MCP Streamable HTTP + SSE traffic.
pub async fn start_http_sse_server(
    host: Arc<McpServerHost>,
    cfg: HttpSseTransportConfig,
    shutdown: CancellationToken,
) -> HubResult<RunningHttpSseServer> {
    let listener = TcpListener::bind(cfg.bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let sse_hubs: Arc<StdMutex<BTreeMap<String, Arc<SessionSseHub>>>> =
        Arc::new(StdMutex::new(BTreeMap::new()));
    let cfg_arc = Arc::new(cfg);
    let loop_shutdown = shutdown.clone();

    let join_handle = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                biased;
                _ = loop_shutdown.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((stream, _peer)) = accepted else {
                continue;
            };
            let host_cl = Arc::clone(&host);
            let cfg_cl = Arc::clone(&cfg_arc);
            let hubs_cl = Arc::clone(&sse_hubs);
            let conn_shutdown = loop_shutdown.clone();
            tokio::spawn(async move {
                let _ = handle_tcp_connection(stream, host_cl, cfg_cl, hubs_cl, conn_shutdown).await;
            });
        }
    });

    Ok(RunningHttpSseServer {
        local_addr,
        shutdown,
        join_handle,
    })
}

async fn handle_tcp_connection(
    stream: TcpStream,
    host: Arc<McpServerHost>,
    cfg: Arc<HttpSseTransportConfig>,
    sse_hubs: Arc<StdMutex<BTreeMap<String, Arc<SessionSseHub>>>>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let Some(req) = read_http_request(&mut reader, cfg.max_body_bytes).await? else {
        return Ok(());
    };

    if !origin_is_allowed(&req.headers, &cfg.allowed_origins) {
        return write_http_response(
            &mut write_half,
            "403 Forbidden",
            "application/json",
            &[],
            r#"{"error":"origin not allowed"}"#,
        )
        .await;
    }

    if let Some(expected_token) = &cfg.bearer_token {
        let expected_hdr = format!("Bearer {expected_token}");
        let authorized = req
            .headers
            .get("authorization")
            .is_some_and(|v| v.trim() == expected_hdr);
        if !authorized {
            return write_http_response(
                &mut write_half,
                "401 Unauthorized",
                "application/json",
                &[],
                r#"{"error":"missing or invalid bearer token"}"#,
            )
            .await;
        }
    }

    if req.method == "OPTIONS" {
        return write_http_response(&mut write_half, "204 No Content", "text/plain", &[], "").await;
    }

    if req.method == "GET" && req.path == "/health" {
        let body = serde_json::json!({
            "status": "ok",
            "active_sessions": host.active_session_count()
        })
        .to_string();
        return write_http_response(&mut write_half, "200 OK", "application/json", &[], &body)
            .await;
    }

    if req.path != cfg.endpoint_path {
        return write_http_response(
            &mut write_half,
            "404 Not Found",
            "application/json",
            &[],
            r#"{"error":"endpoint not found"}"#,
        )
        .await;
    }

    match req.method.as_str() {
        "POST" => handle_post_mcp(&mut write_half, req, &host, &cfg, &sse_hubs).await,
        "GET" => handle_get_sse(&mut write_half, req, &host, &cfg, &sse_hubs, shutdown).await,
        "DELETE" => handle_delete_session(&mut write_half, req, &host, &sse_hubs).await,
        _ => {
            write_http_response(
                &mut write_half,
                "405 Method Not Allowed",
                "application/json",
                &[],
                r#"{"error":"method not allowed"}"#,
            )
            .await
        }
    }
}

async fn handle_post_mcp<W: AsyncWrite + Unpin>(
    writer: &mut W,
    req: ParsedHttpRequest,
    host: &Arc<McpServerHost>,
    cfg: &HttpSseTransportConfig,
    sse_hubs: &Arc<StdMutex<BTreeMap<String, Arc<SessionSseHub>>>>,
) -> io::Result<()> {
    let parsed = match parse_wire_payload(&req.body) {
        Ok(p) => p,
        Err(err) => {
            let body = serde_json::to_string(&JsonRpcResponse::failure(None, err))
                .unwrap_or_default();
            return write_http_response(writer, "400 Bad Request", "application/json", &[], &body)
                .await;
        }
    };

    let is_init = payload_contains_initialize(&parsed);
    let provided_sid = req.headers.get("mcp-session-id").cloned();

    let session = if let Some(sid) = &provided_sid {
        let Some(existing) = host.get_session(sid) else {
            return write_http_response(
                writer,
                "404 Not Found",
                "application/json",
                &[],
                r#"{"error":"unknown or expired Mcp-Session-Id"}"#,
            )
            .await;
        };
        existing
    } else if is_init {
        let (sess, mut rx) = host.open_session(None, cfg.sse_replay_capacity);
        let hub = SessionSseHub::new(cfg.sse_replay_capacity);
        let hub_bg = Arc::clone(&hub);
        sse_hubs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(sess.session_id().to_owned(), hub);
        tokio::spawn(async move {
            while let Some(pkt) = rx.recv().await {
                if let Ok(json_str) = pkt.to_json_string() {
                    hub_bg.publish(pkt.sse_event_type(), json_str);
                }
            }
        });
        sess
    } else {
        return write_http_response(
            writer,
            "400 Bad Request",
            "application/json",
            &[],
            r#"{"error":"missing Mcp-Session-Id header on non-initialize request"}"#,
        )
        .await;
    };

    let sid = session.session_id().to_owned();
    let extra_headers = [("Mcp-Session-Id", sid.as_str())];
    let wants_sse = req
        .headers
        .get("accept")
        .is_some_and(|a| a.contains("text/event-stream"))
        && payload_wants_streaming(&parsed, &req.headers);

    if wants_sse {
        let maybe_hub = sse_hubs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&sid)
            .cloned();
        let mut live_rx = maybe_hub.as_ref().map(|h| h.live_tx.subscribe());
        write_sse_stream_prologue(writer, &extra_headers).await?;

        let response_json = dispatch_parsed(host, &session, parsed).await;
        tokio::task::yield_now().await;
        if let Some(rx) = &mut live_rx {
            while let Ok(ev) = rx.try_recv() {
                write_http_chunk(writer, ev.format_sse().as_bytes()).await?;
            }
        }
        if let Some(final_json) = response_json {
            let final_ev = if let Some(h) = &maybe_hub {
                h.publish("message", final_json)
            } else {
                SequencedSseEvent {
                    seq: 1,
                    event_name: "message".into(),
                    data: final_json,
                }
            };
            write_http_chunk(writer, final_ev.format_sse().as_bytes()).await?;
        }
        return finish_http_chunked(writer).await;
    }

    match dispatch_parsed(host, &session, parsed).await {
        Some(resp_json) => {
            write_http_response(
                writer,
                "200 OK",
                "application/json",
                &extra_headers,
                &resp_json,
            )
            .await
        }
        None => {
            write_http_response(writer, "202 Accepted", "text/plain", &extra_headers, "").await
        }
    }
}

async fn handle_get_sse<W: AsyncWrite + Unpin>(
    writer: &mut W,
    req: ParsedHttpRequest,
    host: &Arc<McpServerHost>,
    cfg: &HttpSseTransportConfig,
    sse_hubs: &Arc<StdMutex<BTreeMap<String, Arc<SessionSseHub>>>>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let Some(sid) = req.headers.get("mcp-session-id") else {
        return write_http_response(
            writer,
            "400 Bad Request",
            "application/json",
            &[],
            r#"{"error":"missing Mcp-Session-Id header"}"#,
        )
        .await;
    };
    if host.get_session(sid).is_none() {
        return write_http_response(
            writer,
            "404 Not Found",
            "application/json",
            &[],
            r#"{"error":"unknown session"}"#,
        )
        .await;
    }
    let Some(hub) = sse_hubs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(sid)
        .cloned()
    else {
        return write_http_response(
            writer,
            "404 Not Found",
            "application/json",
            &[],
            r#"{"error":"session stream unavailable"}"#,
        )
        .await;
    };

    let mut live_rx = hub.live_tx.subscribe();
    let extra = [("Mcp-Session-Id", sid.as_str())];
    write_sse_stream_prologue(writer, &extra).await?;

    let mut highest_sent = 0u64;
    if let Some(last_raw) = req.headers.get("last-event-id")
        && let Ok(last_id) = last_raw.trim().parse::<u64>()
    {
        for missed in hub.replay_after(last_id) {
            highest_sent = missed.seq;
            write_http_chunk(writer, missed.format_sse().as_bytes()).await?;
        }
    }

    let mut ticker = tokio::time::interval(Duration::from_millis(cfg.keepalive_interval_ms.max(250)));
    ticker.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            recv_res = live_rx.recv() => {
                match recv_res {
                    Ok(ev) if ev.seq > highest_sent => {
                        highest_sent = ev.seq;
                        write_http_chunk(writer, ev.format_sse().as_bytes()).await?;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ticker.tick() => {
                if host.get_session(sid).is_none() {
                    break;
                }
                write_http_chunk(writer, b": keepalive\n\n").await?;
            }
        }
    }
    finish_http_chunked(writer).await
}

async fn handle_delete_session<W: AsyncWrite + Unpin>(
    writer: &mut W,
    req: ParsedHttpRequest,
    host: &Arc<McpServerHost>,
    sse_hubs: &Arc<StdMutex<BTreeMap<String, Arc<SessionSseHub>>>>,
) -> io::Result<()> {
    let Some(sid) = req.headers.get("mcp-session-id") else {
        return write_http_response(
            writer,
            "400 Bad Request",
            "application/json",
            &[],
            r#"{"error":"missing Mcp-Session-Id"}"#,
        )
        .await;
    };
    sse_hubs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(sid);
    if host.close_session(sid) {
        write_http_response(writer, "200 OK", "application/json", &[], r#"{"closed":true}"#).await
    } else {
        write_http_response(
            writer,
            "404 Not Found",
            "application/json",
            &[],
            r#"{"error":"unknown session"}"#,
        )
        .await
    }
}

async fn dispatch_parsed(
    host: &McpServerHost,
    session: &Arc<crate::mcp_hub::server::McpServerSession>,
    parsed: ParsedWirePayload,
) -> Option<String> {
    match parsed {
        ParsedWirePayload::Single(frame) => {
            let resp = host.dispatch_frame(session, frame).await?;
            serde_json::to_string(&resp).ok()
        }
        ParsedWirePayload::Batch(frames) => {
            let mut out = Vec::new();
            for f in frames {
                if let Some(r) = host.dispatch_frame(session, f).await {
                    out.push(r);
                }
            }
            if out.is_empty() {
                None
            } else {
                serde_json::to_string(&out).ok()
            }
        }
    }
}

fn payload_contains_initialize(parsed: &ParsedWirePayload) -> bool {
    match parsed {
        ParsedWirePayload::Single(InboundWireFrame::Request(r)) => r.method == "initialize",
        ParsedWirePayload::Batch(items) => items
            .iter()
            .any(|f| matches!(f, InboundWireFrame::Request(r) if r.method == "initialize")),
        _ => false,
    }
}

fn payload_wants_streaming(parsed: &ParsedWirePayload, headers: &BTreeMap<String, String>) -> bool {
    if headers.get("x-mcp-stream").is_some_and(|v| v == "sse") {
        return true;
    }
    match parsed {
        ParsedWirePayload::Single(InboundWireFrame::Request(r)) => r.progress_token().is_some(),
        ParsedWirePayload::Batch(items) => items.iter().any(
            |f| matches!(f, InboundWireFrame::Request(r) if r.progress_token().is_some()),
        ),
        _ => false,
    }
}

fn origin_is_allowed(headers: &BTreeMap<String, String>, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    match headers.get("origin") {
        None => true,
        Some(orig) => allowed.iter().any(|a| a.eq_ignore_ascii_case(orig.trim())),
    }
}

async fn read_http_request<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_body: usize,
) -> io::Result<Option<ParsedHttpRequest>> {
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).await? == 0 {
        return Ok(None);
    }
    let mut parts = req_line.trim().split_whitespace();
    let method = parts.next().unwrap_or("").to_uppercase();
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target
        .split_once('?')
        .map_or(raw_target, |(p, _)| p)
        .to_owned();

    let mut headers = BTreeMap::new();
    for _ in 0..64 {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_len > max_body {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP body exceeds max_body_bytes",
        ));
    }
    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body_bytes).await?;
    }
    let body = String::from_utf8(body_bytes).map_err(|err| {
        io::Error::new(io::ErrorKind::InvalidData, format!("non-UTF8 body: {err}"))
    })?;
    Ok(Some(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

async fn write_http_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        writer.write_all(body.as_bytes()).await?;
    }
    writer.flush().await
}

async fn write_sse_stream_prologue<W: AsyncWrite + Unpin>(
    writer: &mut W,
    extra_headers: &[(&str, &str)],
) -> io::Result<()> {
    let mut head = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n",
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    writer.flush().await
}

async fn write_http_chunk<W: AsyncWrite + Unpin>(writer: &mut W, data: &[u8]) -> io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let prefix = format!("{:X}\r\n", data.len());
    writer.write_all(prefix.as_bytes()).await?;
    writer.write_all(data).await?;
    writer.write_all(b"\r\n").await?;
    writer.flush().await
}

async fn finish_http_chunked<W: AsyncWrite + Unpin>(writer: &mut W) -> io::Result<()> {
    writer.write_all(b"0\r\n\r\n").await?;
    writer.flush().await
}

#[allow(dead_code)]
fn _assert_types(_p: &ServerOutboundPacket, _e: &JsonRpcError) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streamable_http_sse_initialize_progress_and_delete() {
        let host = Arc::new(McpServerHost::default());
        let running = start_http_sse_server(
            Arc::clone(&host),
            HttpSseTransportConfig::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let url = format!("http://{}/mcp", running.local_addr());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let init_res = client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"http-test","version":"1.0"}}}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(init_res.status(), 200);
        let sid = init_res
            .headers()
            .get("mcp-session-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        let sse_res = client
            .post(&url)
            .header("Mcp-Session-Id", &sid)
            .header("Accept", "application/json, text/event-stream")
            .body(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"aumn_echo_transform","arguments":{"text":"mcp","mode":"uppercase"},"_meta":{"progressToken":"p1"}}}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(sse_res.status(), 200);
        let sse_text = sse_res.text().await.unwrap();
        assert!(sse_text.contains("notifications/progress"));
        assert!(sse_text.contains("MCP"));

        let del_res = client
            .delete(&url)
            .header("Mcp-Session-Id", &sid)
            .send()
            .await
            .unwrap();
        assert_eq!(del_res.status(), 200);
        running.shutdown().await;
    }
}
