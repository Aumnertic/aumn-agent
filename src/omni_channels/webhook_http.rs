use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::error::{OmniError, OmniResult, PlatformId};

/// Parsed inbound HTTP/1.1 webhook request delivered to an adapter endpoint handler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawWebhookRequest {
    pub method: String,
    pub path: String,
    pub query_params: BTreeMap<String, String>,
    /// Lowercased HTTP header names mapped to trimmed values.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    pub remote_addr: Option<String>,
}

impl RawWebhookRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    pub fn body_utf8(&self, platform: PlatformId) -> OmniResult<&str> {
        std::str::from_utf8(&self.body).map_err(|e| OmniError::MalformedWirePayload {
            platform,
            reason: format!("webhook body is not valid UTF-8: {e}"),
        })
    }

    pub fn parse_form_urlencoded(&self, platform: PlatformId) -> OmniResult<BTreeMap<String, String>> {
        let text = self.body_utf8(platform)?;
        Ok(parse_urlencoded_pairs(text))
    }
}

/// Outbound HTTP/1.1 response returned immediately to the webhook caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawWebhookResponse {
    pub status: u16,
    pub content_type: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl RawWebhookResponse {
    pub fn json(status: u16, payload: &serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8".into(),
            headers: BTreeMap::new(),
            body: serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec()),
        }
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".into(),
            headers: BTreeMap::new(),
            body: body.into().into_bytes(),
        }
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".into(),
            headers: BTreeMap::new(),
            body: Vec::new(),
        }
    }
}

#[async_trait]
pub trait WebhookEndpointHandler: Send + Sync {
    fn platform(&self) -> PlatformId;
    async fn handle_request(&self, req: RawWebhookRequest, now_ms: i64) -> RawWebhookResponse;
}

/// Pure-Tokio HTTP/1.1 webhook ingress server supporting `Content-Length`, `Transfer-Encoding: chunked`,
/// strict body size caps, URL-encoded form parsing, and path routing across protocol adapters.
pub struct WebhookIngressServer {
    routes: HashMap<String, Arc<dyn WebhookEndpointHandler>>,
    max_body_bytes: usize,
}

impl Default for WebhookIngressServer {
    fn default() -> Self {
        Self::new(2 * 1024 * 1024)
    }
}

impl WebhookIngressServer {
    pub fn new(max_body_bytes: usize) -> Self {
        Self {
            routes: HashMap::new(),
            max_body_bytes: max_body_bytes.clamp(4_096, 16 * 1024 * 1024),
        }
    }

    pub fn register_route(&mut self, path: impl Into<String>, handler: Arc<dyn WebhookEndpointHandler>) {
        let mut p = path.into();
        if !p.starts_with('/') {
            p.insert(0, '/');
        }
        self.routes.insert(normalize_route_path(&p), handler);
    }

    pub async fn dispatch_request(&self, req: RawWebhookRequest, now_ms: i64) -> RawWebhookResponse {
        if req.method == "GET" && req.path == "/healthz" {
            return RawWebhookResponse::json(200, &serde_json::json!({ "ok": true }));
        }
        let norm = normalize_route_path(&req.path);
        let Some(handler) = self.routes.get(&norm) else {
            return RawWebhookResponse::json(
                404,
                &serde_json::json!({ "error": "unknown_webhook_route", "path": norm }),
            );
        };
        handler.handle_request(req, now_ms).await
    }

    /// Bind `addr` on `tokio::net::TcpListener` and serve incoming webhook requests until `cancel` triggers.
    pub async fn bind_and_serve(
        self: Arc<Self>,
        addr: SocketAddr,
        cancel: CancellationToken,
    ) -> std::io::Result<SocketAddr> {
        let listener = TcpListener::bind(addr).await?;
        let bound_addr = listener.local_addr()?;
        let server = self;

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, peer)) = accepted else { continue };
                        let srv = Arc::clone(&server);
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, peer, srv).await;
                        });
                    }
                }
            }
        });
        Ok(bound_addr)
    }
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    server: Arc<WebhookIngressServer>,
) -> std::io::Result<()> {
    let (reader_half, mut writer_half) = stream.into_split();
    let mut reader = BufReader::new(reader_half);

    let parsed = read_http1_request(&mut reader, server.max_body_bytes, Some(peer.to_string())).await;
    let resp = match parsed {
        Ok(req) => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1_000, |d| d.as_millis() as i64);
            server.dispatch_request(req, now_ms).await
        }
        Err(HttpParseFailure::PayloadTooLarge) => RawWebhookResponse::json(
            413,
            &serde_json::json!({ "error": "payload_too_large" }),
        ),
        Err(HttpParseFailure::BadRequest(msg)) => RawWebhookResponse::json(
            400,
            &serde_json::json!({ "error": "bad_request", "detail": msg }),
        ),
    };

    write_http1_response(&mut writer_half, &resp).await
}

#[derive(Debug)]
pub enum HttpParseFailure {
    BadRequest(String),
    PayloadTooLarge,
}

/// Parse a complete HTTP/1.1 request (headers + `Content-Length` or `chunked` body) from an async stream.
pub async fn read_http1_request<R: AsyncReadExt + Unpin>(
    reader: &mut BufReader<R>,
    max_body_bytes: usize,
    remote_addr: Option<String>,
) -> Result<RawWebhookRequest, HttpParseFailure> {
    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .await
        .map_err(|e| HttpParseFailure::BadRequest(e.to_string()))?;
    if n == 0 {
        return Err(HttpParseFailure::BadRequest("empty connection".into()));
    }
    if request_line.len() > 8_192 {
        return Err(HttpParseFailure::BadRequest("request line too long".into()));
    }

    let mut parts = request_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpParseFailure::BadRequest("missing HTTP method".into()))?
        .to_ascii_uppercase();
    let raw_target = parts
        .next()
        .ok_or_else(|| HttpParseFailure::BadRequest("missing request URI".into()))?;

    let (raw_path, query_params) = match raw_target.split_once('?') {
        Some((p, q)) => (percent_decode(p), parse_urlencoded_pairs(q)),
        None => (percent_decode(raw_target), BTreeMap::new()),
    };

    let mut headers = BTreeMap::new();
    for _ in 0..128 {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|e| HttpParseFailure::BadRequest(e.to_string()))?;
        if read == 0 {
            return Err(HttpParseFailure::BadRequest("unexpected EOF in headers".into()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let Some((name, val)) = trimmed.split_once(':') else {
            return Err(HttpParseFailure::BadRequest("malformed header line".into()));
        };
        headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        read_chunked_body(reader, max_body_bytes).await?
    } else if let Some(cl_raw) = headers.get("content-length") {
        let len = cl_raw
            .parse::<usize>()
            .map_err(|_| HttpParseFailure::BadRequest("invalid content-length".into()))?;
        if len > max_body_bytes {
            return Err(HttpParseFailure::PayloadTooLarge);
        }
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .await
            .map_err(|e| HttpParseFailure::BadRequest(format!("incomplete body: {e}")))?;
        buf
    } else {
        Vec::new()
    };

    Ok(RawWebhookRequest {
        method,
        path: raw_path,
        query_params,
        headers,
        body,
        remote_addr,
    })
}

async fn read_chunked_body<R: AsyncReadExt + Unpin>(
    reader: &mut BufReader<R>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, HttpParseFailure> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        reader
            .read_line(&mut size_line)
            .await
            .map_err(|e| HttpParseFailure::BadRequest(e.to_string()))?;
        let hex_part = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| HttpParseFailure::BadRequest("invalid chunk size hex".into()))?;
        if chunk_len == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer).await;
            break;
        }
        if out.len().saturating_add(chunk_len) > max_body_bytes {
            return Err(HttpParseFailure::PayloadTooLarge);
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader
            .read_exact(&mut out[start..])
            .await
            .map_err(|e| HttpParseFailure::BadRequest(e.to_string()))?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .map_err(|e| HttpParseFailure::BadRequest(e.to_string()))?;
    }
    Ok(out)
}

async fn write_http1_response<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    resp: &RawWebhookResponse,
) -> std::io::Result<()> {
    let reason = match resp.status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        _ => "Internal Server Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.content_type,
        resp.body.len()
    );
    for (k, v) in &resp.headers {
        if !k.contains(['\r', '\n']) && !v.contains(['\r', '\n']) {
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    if !resp.body.is_empty() {
        writer.write_all(&resp.body).await?;
    }
    writer.flush().await
}

pub fn parse_urlencoded_pairs(query: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

pub fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'+' => {
                out.push(b' ');
                idx += 1;
            }
            b'%' if idx + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[idx + 1]), hex_nibble(bytes[idx + 2])) {
                    out.push((hi << 4) | lo);
                    idx += 3;
                } else {
                    out.push(b'%');
                    idx += 1;
                }
            }
            b => {
                out.push(b);
                idx += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

pub(crate) fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let bytes = hex.trim().as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn normalize_route_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.len() > 1 && trimmed.ends_with('/') {
        trimmed.trim_end_matches('/').to_string()
    } else {
        trimmed.to_string()
    }
}
