//! Pure-Tokio HTTP/1.1 wire parser, chunked transfer decoder/encoder,
//! percent-encoded query & cookie handling, and streaming response writer.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::control_plane::error::{
    ControlPlaneError, CpResult, ErrorCode, HttpStatus, ProblemDetails, now_epoch_ms,
};

/// Supported HTTP/1.1 request methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Head,
}

impl HttpMethod {
    pub const ALL: [Self; 7] = [
        Self::Get,
        Self::Post,
        Self::Put,
        Self::Patch,
        Self::Delete,
        Self::Options,
        Self::Head,
    ];

    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "GET" => Some(Self::Get),
            "POST" => Some(Self::Post),
            "PUT" => Some(Self::Put),
            "PATCH" => Some(Self::Patch),
            "DELETE" => Some(Self::Delete),
            "OPTIONS" => Some(Self::Options),
            "HEAD" => Some(Self::Head),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Options => "OPTIONS",
            Self::Head => "HEAD",
        }
    }

    pub const fn is_safe(self) -> bool {
        matches!(self, Self::Get | Self::Head | Self::Options)
    }

    pub const fn is_idempotent(self) -> bool {
        matches!(
            self,
            Self::Get | Self::Head | Self::Options | Self::Put | Self::Delete
        )
    }

    pub const fn requires_csrf_protection(self) -> bool {
        matches!(self, Self::Post | Self::Put | Self::Patch | Self::Delete)
    }
}

impl fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Supported HTTP protocol versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HttpVersion {
    Http10,
    Http11,
}

impl HttpVersion {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "HTTP/1.0" => Some(Self::Http10),
            "HTTP/1.1" => Some(Self::Http11),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http10 => "HTTP/1.0",
            Self::Http11 => "HTTP/1.1",
        }
    }

    pub const fn default_keep_alive(self) -> bool {
        matches!(self, Self::Http11)
    }
}

/// Sanitizes header values by stripping CR/LF bytes to prevent HTTP response splitting.
pub fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
        .collect()
}

/// Order-preserving, case-insensitive HTTP header collection supporting multi-value headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers {
    entries: Vec<(String, String)>,
}

impl Headers {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap),
        }
    }

    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name_str = sanitize_header_value(&name.into());
        let val_str = sanitize_header_value(&value.into());
        self.entries
            .retain(|(existing, _)| !existing.eq_ignore_ascii_case(&name_str));
        self.entries.push((name_str, val_str));
    }

    pub fn append(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name_str = sanitize_header_value(&name.into());
        let val_str = sanitize_header_value(&value.into());
        self.entries.push((name_str, val_str));
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        self.entries.len() != before
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entries
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            .map(|(_, val)| val.as_str())
    }

    pub fn get_all(&self, name: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(existing, _)| existing.eq_ignore_ascii_case(name))
            .map(|(_, val)| val.as_str())
            .collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn content_type(&self) -> Option<&str> {
        self.get("content-type")
            .map(|ct| ct.split(';').next().unwrap_or(ct).trim())
    }

    pub fn content_length(&self) -> Result<Option<usize>, WireParseError> {
        let vals = self.get_all("content-length");
        if vals.is_empty() {
            return Ok(None);
        }
        let first = vals[0]
            .trim()
            .parse::<usize>()
            .map_err(|_| WireParseError::InvalidContentLength)?;
        for other in &vals[1..] {
            let parsed = other
                .trim()
                .parse::<usize>()
                .map_err(|_| WireParseError::InvalidContentLength)?;
            if parsed != first {
                return Err(WireParseError::ConflictingTransferLength);
            }
        }
        Ok(Some(first))
    }

    pub fn is_chunked(&self) -> bool {
        self.get_all("transfer-encoding").iter().any(|val| {
            val.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
        })
    }

    pub fn keep_alive(&self, version: HttpVersion) -> bool {
        if let Some(conn) = self.get("connection") {
            let has_close = conn
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("close"));
            if has_close {
                return false;
            }
            let has_ka = conn
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("keep-alive"));
            if has_ka {
                return true;
            }
        }
        version.default_keep_alive()
    }

    pub fn bearer_token(&self) -> Option<&str> {
        let auth = self.get("authorization")?.trim();
        let (scheme, rest) = auth.split_once(' ')?;
        if scheme.eq_ignore_ascii_case("bearer") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        None
    }

    pub fn accept_includes(&self, media_type: &str) -> bool {
        let Some(accept) = self.get("accept") else {
            return true;
        };
        accept.split(',').any(|item| {
            let mime = item.split(';').next().unwrap_or("").trim();
            mime == "*/*" || mime.eq_ignore_ascii_case(media_type)
        })
    }
}

/// Percent-decodes URL query or path segments (`%XX` and optional `+` -> space).
pub fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'+' if plus_as_space => {
                out.push(b' ');
                idx += 1;
            }
            b'%' if idx + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2])) {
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

/// Percent-encodes arbitrary UTF-8 strings into RFC 3986 unreserved characters.
pub fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() + 8);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0F)]));
        }
    }
    out
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parsed URL query parameters supporting duplicate keys and typed extraction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryParams {
    pairs: Vec<(String, String)>,
}

impl QueryParams {
    pub fn parse(raw_query: &str) -> Self {
        let trimmed = raw_query.strip_prefix('?').unwrap_or(raw_query);
        if trimmed.is_empty() {
            return Self::default();
        }
        let mut pairs = Vec::new();
        for part in trimmed.split('&') {
            if part.is_empty() {
                continue;
            }
            let (raw_k, raw_v) = part.split_once('=').unwrap_or((part, ""));
            pairs.push((percent_decode(raw_k, true), percent_decode(raw_v, true)));
        }
        Self { pairs }
    }

    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key_s = key.into();
        self.pairs.retain(|(k, _)| k != &key_s);
        self.pairs.push((key_s, value.into()));
    }

    pub fn append(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.pairs.push((key.into(), value.into()));
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn get_all(&self, key: &str) -> Vec<&str> {
        self.pairs
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn get_parsed<T: FromStr>(&self, key: &str) -> CpResult<Option<T>> {
        let Some(raw) = self.get(key) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        raw.parse::<T>().map(Some).map_err(|_| {
            ControlPlaneError::single_violation(
                key,
                "invalid_query_param",
                format!("failed to parse query parameter `{key}` from `{raw}`"),
            )
        })
    }

    pub fn get_bool(&self, key: &str) -> CpResult<Option<bool>> {
        let Some(raw) = self.get(key) else {
            return Ok(None);
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(Some(true)),
            "false" | "0" | "no" | "off" => Ok(Some(false)),
            _ => Err(ControlPlaneError::single_violation(
                key,
                "invalid_boolean",
                format!("expected boolean value for `{key}`, got `{raw}`"),
            )),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.pairs.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    pub fn to_query_string(&self) -> String {
        self.pairs
            .iter()
            .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
            .collect::<Vec<_>>()
            .join("&")
    }
}

/// Cookie `SameSite` policy attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

impl SameSite {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "Strict",
            Self::Lax => "Lax",
            Self::None => "None",
        }
    }
}

/// Builder for `Set-Cookie` headers with secure defaults for localhost Studio sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetCookie {
    pub name: String,
    pub value: String,
    pub path: String,
    pub domain: Option<String>,
    pub max_age_secs: Option<i64>,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: SameSite,
}

impl SetCookie {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: sanitize_header_value(&name.into()),
            value: sanitize_header_value(&value.into()),
            path: "/".to_string(),
            domain: None,
            max_age_secs: None,
            http_only: true,
            secure: false,
            same_site: SameSite::Strict,
        }
    }

    pub fn clearing(name: impl Into<String>) -> Self {
        Self::new(name, "").with_max_age(0)
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = sanitize_header_value(&path.into());
        self
    }

    pub fn with_max_age(mut self, secs: i64) -> Self {
        self.max_age_secs = Some(secs);
        self
    }

    pub fn with_http_only(mut self, http_only: bool) -> Self {
        self.http_only = http_only;
        self
    }

    pub fn with_secure(mut self, secure: bool) -> Self {
        self.secure = secure;
        self
    }

    pub fn with_same_site(mut self, same_site: SameSite) -> Self {
        self.same_site = same_site;
        self
    }

    pub fn encode(&self) -> String {
        let mut parts = vec![format!("{}={}", self.name, self.value)];
        if !self.path.is_empty() {
            parts.push(format!("Path={}", self.path));
        }
        if let Some(domain) = &self.domain {
            parts.push(format!("Domain={domain}"));
        }
        if let Some(max_age) = self.max_age_secs {
            parts.push(format!("Max-Age={max_age}"));
        }
        if self.http_only {
            parts.push("HttpOnly".to_string());
        }
        if self.secure {
            parts.push("Secure".to_string());
        }
        parts.push(format!("SameSite={}", self.same_site.as_str()));
        parts.join("; ")
    }
}

/// Parsed inbound `Cookie` header jar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookieJar {
    cookies: BTreeMap<String, String>,
}

impl CookieJar {
    pub fn from_headers(headers: &Headers) -> Self {
        let mut cookies = BTreeMap::new();
        for header_val in headers.get_all("cookie") {
            for item in header_val.split(';') {
                let trimmed = item.trim();
                if let Some((k, v)) = trimmed.split_once('=') {
                    let key = k.trim();
                    let val = v.trim().trim_matches('"');
                    if !key.is_empty() {
                        cookies.insert(key.to_string(), val.to_string());
                    }
                }
            }
        }
        Self { cookies }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.cookies.get(name).map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }
}

/// Defensive wire parser limits protecting the local server from memory exhaustion.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct HttpLimits {
    pub max_request_line_bytes: usize,
    pub max_headers: usize,
    pub max_header_line_bytes: usize,
    pub max_total_header_bytes: usize,
    pub max_body_bytes: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_request_line_bytes: 8 * 1024,
            max_headers: 96,
            max_header_line_bytes: 8 * 1024,
            max_total_header_bytes: 64 * 1024,
            max_body_bytes: 4 * 1024 * 1024,
        }
    }
}

/// Low-level HTTP/1.1 framing errors encountered before route dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireParseError {
    MalformedRequestLine,
    UnsupportedMethod(String),
    UnsupportedVersion(String),
    InvalidTarget(String),
    UriTooLong,
    HeaderTooLarge,
    TooManyHeaders,
    MalformedHeader,
    ConflictingTransferLength,
    InvalidContentLength,
    InvalidChunkedEncoding,
    PayloadTooLarge(usize),
    UnexpectedEof,
    Io(String),
}

impl WireParseError {
    pub fn to_control_plane_error(&self) -> ControlPlaneError {
        match self {
            Self::MalformedRequestLine => {
                ControlPlaneError::bad_request("malformed HTTP/1.1 request line")
            }
            Self::UnsupportedMethod(m) => ControlPlaneError::new(
                ErrorCode::MethodNotAllowed,
                format!("unsupported HTTP method `{m}`"),
            )
            .with_status(HttpStatus::NOT_IMPLEMENTED),
            Self::UnsupportedVersion(v) => {
                ControlPlaneError::bad_request(format!("unsupported HTTP version `{v}`"))
            }
            Self::InvalidTarget(t) => {
                ControlPlaneError::bad_request(format!("invalid request target `{t}`"))
            }
            Self::UriTooLong => ControlPlaneError::new(
                ErrorCode::BadRequest,
                "request URI exceeds maximum length",
            )
            .with_status(HttpStatus::URI_TOO_LONG),
            Self::HeaderTooLarge | Self::TooManyHeaders => ControlPlaneError::new(
                ErrorCode::HeaderTooLarge,
                "request headers exceed configured size or count limits",
            ),
            Self::MalformedHeader => {
                ControlPlaneError::bad_request("malformed HTTP header line")
            }
            Self::ConflictingTransferLength => ControlPlaneError::bad_request(
                "conflicting Content-Length and Transfer-Encoding headers",
            ),
            Self::InvalidContentLength => {
                ControlPlaneError::bad_request("invalid Content-Length header")
            }
            Self::InvalidChunkedEncoding => {
                ControlPlaneError::bad_request("malformed chunked transfer body")
            }
            Self::PayloadTooLarge(max) => ControlPlaneError::payload_too_large(*max),
            Self::UnexpectedEof => {
                ControlPlaneError::bad_request("unexpected EOF while reading request body")
            }
            Self::Io(msg) => ControlPlaneError::internal(format!("socket read error: {msg}")),
        }
    }
}

/// Normalizes a raw HTTP request target into `(canonical_path, raw_query)`.
/// Rejects directory traversal (`..`) above root and malformed targets.
pub fn normalize_request_target(raw_target: &str) -> Result<(String, Option<String>), WireParseError> {
    if raw_target == "*" {
        return Ok(("*".to_string(), None));
    }
    let without_fragment = raw_target.split('#').next().unwrap_or(raw_target);
    let (raw_path, raw_query) = match without_fragment.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (without_fragment, None),
    };
    if !raw_path.starts_with('/') {
        return Err(WireParseError::InvalidTarget(raw_target.to_string()));
    }
    let mut stack: Vec<String> = Vec::new();
    for seg in raw_path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        let decoded = percent_decode(seg, false);
        if decoded == "." || decoded.is_empty() {
            continue;
        }
        if decoded == ".." || decoded.contains('\0') {
            return Err(WireParseError::InvalidTarget(raw_target.to_string()));
        }
        stack.push(decoded);
    }
    let canonical = if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    };
    Ok((canonical, raw_query))
}

/// Parsed inbound HTTP/1.1 request ready for middleware & router dispatch.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub raw_target: String,
    pub path: String,
    pub raw_query: Option<String>,
    pub query: QueryParams,
    pub version: HttpVersion,
    pub headers: Headers,
    pub cookies: CookieJar,
    pub body: Bytes,
    pub peer_addr: Option<SocketAddr>,
    pub request_id: String,
    pub received_at_ms: i64,
}

impl HttpRequest {
    pub fn synthetic(method: HttpMethod, target: &str) -> Self {
        let (path, raw_query) =
            normalize_request_target(target).unwrap_or_else(|_| ("/".to_string(), None));
        let query = raw_query
            .as_deref()
            .map(QueryParams::parse)
            .unwrap_or_default();
        Self {
            method,
            raw_target: target.to_string(),
            path,
            raw_query,
            query,
            version: HttpVersion::Http11,
            headers: Headers::new(),
            cookies: CookieJar::default(),
            body: Bytes::new(),
            peer_addr: None,
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            received_at_ms: now_epoch_ms(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name, value);
        self.cookies = CookieJar::from_headers(&self.headers);
        self
    }

    pub fn with_body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    pub fn with_json_body<T: Serialize>(mut self, payload: &T) -> Self {
        let encoded = serde_json::to_vec(payload).unwrap_or_default();
        self.headers
            .insert("Content-Type", "application/json; charset=utf-8");
        self.headers
            .insert("Content-Length", encoded.len().to_string());
        self.body = Bytes::from(encoded);
        self
    }

    pub fn with_peer_addr(mut self, addr: SocketAddr) -> Self {
        self.peer_addr = Some(addr);
        self
    }

    pub fn body_str(&self) -> CpResult<&str> {
        std::str::from_utf8(&self.body)
            .map_err(|_| ControlPlaneError::bad_request("request body is not valid UTF-8"))
    }
}

/// Active Server-Sent Events stream handle consumed by the HTTP/1.1 connection writer.
#[derive(Debug)]
pub struct SseStreamHandle {
    pub initial_frames: Vec<Bytes>,
    pub receiver: mpsc::Receiver<Bytes>,
    pub keepalive_interval: Duration,
}

/// Outbound HTTP response body variants supporting buffered, chunked, and SSE payloads.
#[derive(Debug)]
pub enum ResponseBody {
    Empty,
    Fixed(Bytes),
    Chunks(Vec<Bytes>),
    Sse(SseStreamHandle),
}

impl ResponseBody {
    pub fn buffered_bytes(&self) -> Option<Bytes> {
        match self {
            Self::Empty => Some(Bytes::new()),
            Self::Fixed(b) => Some(b.clone()),
            Self::Chunks(chunks) => {
                let total: usize = chunks.iter().map(Bytes::len).sum();
                let mut buf = BytesMut::with_capacity(total);
                for chunk in chunks {
                    buf.extend_from_slice(chunk);
                }
                Some(buf.freeze())
            }
            Self::Sse(_) => None,
        }
    }

    pub const fn is_sse(&self) -> bool {
        matches!(self, Self::Sse(_))
    }
}

/// Outbound HTTP/1.1 response envelope.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: HttpStatus,
    pub headers: Headers,
    pub body: ResponseBody,
}

impl HttpResponse {
    pub fn new(status: HttpStatus) -> Self {
        Self {
            status,
            headers: Headers::new(),
            body: ResponseBody::Empty,
        }
    }

    pub fn ok() -> Self {
        Self::new(HttpStatus::OK)
    }

    pub fn no_content() -> Self {
        Self::new(HttpStatus::NO_CONTENT)
    }

    pub fn not_modified(etag: &str) -> Self {
        Self::new(HttpStatus::NOT_MODIFIED).with_header("ETag", etag)
    }

    pub fn redirect(status: HttpStatus, location: impl Into<String>) -> Self {
        Self::new(status).with_header("Location", location)
    }

    pub fn text(status: HttpStatus, text: impl Into<String>) -> Self {
        let bytes = Bytes::from(text.into().into_bytes());
        Self::bytes(status, "text/plain; charset=utf-8", bytes)
    }

    pub fn html(status: HttpStatus, html: impl Into<String>) -> Self {
        let bytes = Bytes::from(html.into().into_bytes());
        Self::bytes(status, "text/html; charset=utf-8", bytes)
    }

    pub fn svg(status: HttpStatus, svg: impl Into<String>) -> Self {
        let bytes = Bytes::from(svg.into().into_bytes());
        Self::bytes(status, "image/svg+xml; charset=utf-8", bytes)
    }

    pub fn bytes(status: HttpStatus, content_type: &str, payload: impl Into<Bytes>) -> Self {
        let data = payload.into();
        let mut headers = Headers::with_capacity(4);
        headers.insert("Content-Type", content_type);
        headers.insert("Content-Length", data.len().to_string());
        Self {
            status,
            headers,
            body: ResponseBody::Fixed(data),
        }
    }

    pub fn chunked(status: HttpStatus, content_type: &str, chunks: Vec<Bytes>) -> Self {
        let mut headers = Headers::with_capacity(4);
        headers.insert("Content-Type", content_type);
        headers.insert("Transfer-Encoding", "chunked");
        Self {
            status,
            headers,
            body: ResponseBody::Chunks(chunks),
        }
    }

    pub fn json<T: Serialize>(status: HttpStatus, value: &T) -> CpResult<Self> {
        let encoded = serde_json::to_vec(value)
            .map_err(|e| ControlPlaneError::internal(format!("JSON serialization failed: {e}")))?;
        Ok(Self::bytes(
            status,
            "application/json; charset=utf-8",
            Bytes::from(encoded),
        ))
    }

    pub fn problem(problem: &ProblemDetails) -> Self {
        let encoded = serde_json::to_vec(problem).unwrap_or_else(|_| {
            b"{\"title\":\"Internal Server Error\",\"status\":500}".to_vec()
        });
        let status = HttpStatus::from_u16(problem.status).unwrap_or(HttpStatus::INTERNAL_SERVER_ERROR);
        Self::bytes(
            status,
            "application/problem+json; charset=utf-8",
            Bytes::from(encoded),
        )
    }

    pub fn sse(stream: SseStreamHandle) -> Self {
        let mut headers = Headers::with_capacity(6);
        headers.insert("Content-Type", "text/event-stream; charset=utf-8");
        headers.insert("Cache-Control", "no-cache, no-transform");
        headers.insert("Connection", "keep-alive");
        headers.insert("X-Accel-Buffering", "no");
        Self {
            status: HttpStatus::OK,
            headers,
            body: ResponseBody::Sse(stream),
        }
    }

    pub fn with_status(mut self, status: HttpStatus) -> Self {
        self.status = status;
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name, value);
        self
    }

    pub fn with_cookie(mut self, cookie: &SetCookie) -> Self {
        self.headers.append("Set-Cookie", cookie.encode());
        self
    }
}

/// Conversion trait allowing handlers to return typed results, JSON envelopes, or raw responses.
pub trait IntoResponse {
    fn into_response(self) -> HttpResponse;
}

impl IntoResponse for HttpResponse {
    fn into_response(self) -> HttpResponse {
        self
    }
}

impl IntoResponse for ControlPlaneError {
    fn into_response(self) -> HttpResponse {
        let problem = self.to_problem_details(None, None);
        let mut resp = HttpResponse::problem(&problem);
        for (name, val) in &self.headers {
            resp.headers.insert(name.clone(), val.clone());
        }
        resp
    }
}

impl<T: IntoResponse> IntoResponse for CpResult<T> {
    fn into_response(self) -> HttpResponse {
        match self {
            Ok(val) => val.into_response(),
            Err(err) => err.into_response(),
        }
    }
}

/// Reads a single HTTP/1.1 request from a buffered async stream.
/// Returns `Ok(None)` on clean EOF between keep-alive requests.
pub async fn read_http_request<R, W>(
    reader: &mut BufReader<R>,
    mut continue_writer: Option<&mut W>,
    limits: &HttpLimits,
    peer_addr: Option<SocketAddr>,
) -> Result<Option<HttpRequest>, WireParseError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let request_line = loop {
        let Some(line) = read_crlf_line(reader, limits.max_request_line_bytes).await? else {
            return Ok(None);
        };
        if !line.is_empty() {
            break line;
        }
    };

    let mut parts = request_line.split_ascii_whitespace();
    let method_tok = parts.next().ok_or(WireParseError::MalformedRequestLine)?;
    let raw_target = parts.next().ok_or(WireParseError::MalformedRequestLine)?;
    let version_tok = parts.next().ok_or(WireParseError::MalformedRequestLine)?;
    if parts.next().is_some() {
        return Err(WireParseError::MalformedRequestLine);
    }

    if raw_target.len() > limits.max_request_line_bytes {
        return Err(WireParseError::UriTooLong);
    }
    let method = HttpMethod::parse(method_tok)
        .ok_or_else(|| WireParseError::UnsupportedMethod(method_tok.to_string()))?;
    let version = HttpVersion::parse(version_tok)
        .ok_or_else(|| WireParseError::UnsupportedVersion(version_tok.to_string()))?;
    let (path, raw_query) = normalize_request_target(raw_target)?;

    let mut headers = Headers::with_capacity(16);
    let mut total_header_bytes = 0usize;
    loop {
        let line = read_crlf_line(reader, limits.max_header_line_bytes)
            .await?
            .ok_or(WireParseError::UnexpectedEof)?;
        if line.is_empty() {
            break;
        }
        total_header_bytes += line.len();
        if total_header_bytes > limits.max_total_header_bytes {
            return Err(WireParseError::HeaderTooLarge);
        }
        if headers.len() >= limits.max_headers {
            return Err(WireParseError::TooManyHeaders);
        }
        let (name, val) = line
            .split_once(':')
            .ok_or(WireParseError::MalformedHeader)?;
        let trimmed_name = name.trim();
        if trimmed_name.is_empty()
            || !trimmed_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(WireParseError::MalformedHeader);
        }
        headers.append(trimmed_name, val.trim());
    }

    let is_chunked = headers.is_chunked();
    let content_len = headers.content_length()?;
    if is_chunked && content_len.is_some() {
        return Err(WireParseError::ConflictingTransferLength);
    }

    if let Some(expect) = headers.get("expect")
        && expect.eq_ignore_ascii_case("100-continue")
        && let Some(writer) = continue_writer.as_deref_mut()
    {
        writer
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .map_err(|e| WireParseError::Io(e.to_string()))?;
        writer
            .flush()
            .await
            .map_err(|e| WireParseError::Io(e.to_string()))?;
    }

    let body = if is_chunked {
        read_chunked_body(reader, limits.max_body_bytes, limits.max_header_line_bytes).await?
    } else if let Some(len) = content_len {
        if len > limits.max_body_bytes {
            return Err(WireParseError::PayloadTooLarge(limits.max_body_bytes));
        }
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .await
            .map_err(|_| WireParseError::UnexpectedEof)?;
        Bytes::from(buf)
    } else {
        Bytes::new()
    };

    let request_id = headers
        .get("x-request-id")
        .filter(|s| !s.is_empty() && s.len() <= 96)
        .map(str::to_string)
        .unwrap_or_else(|| format!("req_{}", Uuid::new_v4().simple()));
    let cookies = CookieJar::from_headers(&headers);
    let query = raw_query
        .as_deref()
        .map(QueryParams::parse)
        .unwrap_or_default();

    Ok(Some(HttpRequest {
        method,
        raw_target: raw_target.to_string(),
        path,
        raw_query,
        query,
        version,
        headers,
        cookies,
        body,
        peer_addr,
        request_id,
        received_at_ms: now_epoch_ms(),
    }))
}

async fn read_crlf_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_len: usize,
) -> Result<Option<String>, WireParseError> {
    let mut raw = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| WireParseError::Io(e.to_string()))?;
        if available.is_empty() {
            if raw.is_empty() {
                return Ok(None);
            }
            return Err(WireParseError::UnexpectedEof);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if raw.len() + pos > max_len {
                return Err(WireParseError::HeaderTooLarge);
            }
            raw.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            let s = String::from_utf8(raw).map_err(|_| WireParseError::MalformedHeader)?;
            return Ok(Some(s));
        }
        let chunk_len = available.len();
        if raw.len() + chunk_len > max_len {
            return Err(WireParseError::HeaderTooLarge);
        }
        raw.extend_from_slice(available);
        reader.consume(chunk_len);
    }
}

async fn read_chunked_body<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_body_bytes: usize,
    max_line_bytes: usize,
) -> Result<Bytes, WireParseError> {
    let mut out = BytesMut::new();
    loop {
        let size_line = read_crlf_line(reader, max_line_bytes)
            .await?
            .ok_or(WireParseError::InvalidChunkedEncoding)?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() {
            return Err(WireParseError::InvalidChunkedEncoding);
        }
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| WireParseError::InvalidChunkedEncoding)?;
        if chunk_size == 0 {
            // Drain optional trailer headers up to terminating blank line.
            loop {
                let trailer = read_crlf_line(reader, max_line_bytes)
                    .await?
                    .ok_or(WireParseError::InvalidChunkedEncoding)?;
                if trailer.is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_size) > max_body_bytes {
            return Err(WireParseError::PayloadTooLarge(max_body_bytes));
        }
        let start = out.len();
        out.resize(start + chunk_size, 0);
        reader
            .read_exact(&mut out[start..])
            .await
            .map_err(|_| WireParseError::InvalidChunkedEncoding)?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .map_err(|_| WireParseError::InvalidChunkedEncoding)?;
        if crlf != *b"\r\n" {
            return Err(WireParseError::InvalidChunkedEncoding);
        }
    }
    Ok(out.freeze())
}

/// Serializes and streams an HTTP/1.1 response (fixed, chunked, or SSE) to an async socket.
/// Returns total payload bytes written.
pub async fn write_http_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut response: HttpResponse,
    head_only: bool,
    keep_alive: bool,
    shutdown: &CancellationToken,
) -> std::io::Result<u64> {
    let allows_body = response.status.allows_body();
    if !response.headers.contains("connection") {
        response.headers.insert(
            "Connection",
            if keep_alive && !response.body.is_sse() {
                "keep-alive"
            } else if response.body.is_sse() {
                "keep-alive"
            } else {
                "close"
            },
        );
    }

    match &response.body {
        ResponseBody::Empty => {
            response.headers.remove("transfer-encoding");
            if allows_body {
                response.headers.insert("Content-Length", "0");
            } else {
                response.headers.remove("content-length");
            }
        }
        ResponseBody::Fixed(bytes) => {
            response.headers.remove("transfer-encoding");
            if allows_body {
                response
                    .headers
                    .insert("Content-Length", bytes.len().to_string());
            } else {
                response.headers.remove("content-length");
            }
        }
        ResponseBody::Chunks(_) => {
            response.headers.remove("content-length");
            if allows_body {
                response.headers.insert("Transfer-Encoding", "chunked");
            }
        }
        ResponseBody::Sse(_) => {
            response.headers.remove("content-length");
            response.headers.remove("transfer-encoding");
        }
    }

    let mut head_buf = Vec::with_capacity(512);
    head_buf.extend_from_slice(
        format!(
            "HTTP/1.1 {} {}\r\n",
            response.status.code(),
            response.status.reason_phrase()
        )
        .as_bytes(),
    );
    for (name, val) in response.headers.iter() {
        head_buf.extend_from_slice(name.as_bytes());
        head_buf.extend_from_slice(b": ");
        head_buf.extend_from_slice(val.as_bytes());
        head_buf.extend_from_slice(b"\r\n");
    }
    head_buf.extend_from_slice(b"\r\n");
    writer.write_all(&head_buf).await?;

    if head_only || !allows_body {
        writer.flush().await?;
        return Ok(0);
    }

    let mut written = 0u64;
    match response.body {
        ResponseBody::Empty => {}
        ResponseBody::Fixed(bytes) => {
            writer.write_all(&bytes).await?;
            written += bytes.len() as u64;
        }
        ResponseBody::Chunks(chunks) => {
            for chunk in chunks {
                if chunk.is_empty() {
                    continue;
                }
                let prefix = format!("{:X}\r\n", chunk.len());
                writer.write_all(prefix.as_bytes()).await?;
                writer.write_all(&chunk).await?;
                writer.write_all(b"\r\n").await?;
                written += chunk.len() as u64;
            }
            writer.write_all(b"0\r\n\r\n").await?;
        }
        ResponseBody::Sse(mut sse) => {
            writer.flush().await?;
            for frame in sse.initial_frames {
                writer.write_all(&frame).await?;
                written += frame.len() as u64;
            }
            writer.flush().await?;
            let mut ticker = tokio::time::interval(sse.keepalive_interval);
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {
                        let bye = b"event: system.shutdown\ndata: {\"reason\":\"server_stopping\"}\n\n";
                        let _ = writer.write_all(bye).await;
                        let _ = writer.flush().await;
                        break;
                    }
                    maybe_frame = sse.receiver.recv() => {
                        let Some(frame) = maybe_frame else {
                            break;
                        };
                        writer.write_all(&frame).await?;
                        writer.flush().await?;
                        written += frame.len() as u64;
                    }
                    _ = ticker.tick() => {
                        let ka = format!(": keepalive {}\n\n", now_epoch_ms());
                        writer.write_all(ka.as_bytes()).await?;
                        writer.flush().await?;
                        written += ka.len() as u64;
                    }
                }
            }
        }
    }
    writer.flush().await?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_codec_and_query_params_round_trip() {
        let q = QueryParams::parse("?q=hello+world%21&limit=25&active=true&tag=a&tag=b");
        assert_eq!(q.get("q"), Some("hello world!"));
        assert_eq!(q.get_parsed::<usize>("limit").unwrap(), Some(25));
        assert_eq!(q.get_bool("active").unwrap(), Some(true));
        assert_eq!(q.get_all("tag"), vec!["a", "b"]);
        let encoded = percent_encode("a/b c?d");
        assert_eq!(percent_decode(&encoded, false), "a/b c?d");
    }

    #[test]
    fn normalize_target_rejects_traversal() {
        let (path, query) =
            normalize_request_target("/api/v1//sessions/./abc?cursor=10#frag").unwrap();
        assert_eq!(path, "/api/v1/sessions/abc");
        assert_eq!(query.as_deref(), Some("cursor=10"));
        assert!(normalize_request_target("/api/v1/../../etc/passwd").is_err());
        assert!(normalize_request_target("http://evil.com/foo").is_err());
    }

    #[tokio::test]
    async fn parses_fixed_and_chunked_http11_requests() {
        let raw = concat!(
            "POST /api/v1/tasks?dry_run=1 HTTP/1.1\r\n",
            "Host: 127.0.0.1:7788\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Cookie: sid=tok_123; theme=dark\r\n",
            "\r\n",
            "7\r\n",
            "{\"ok\":t\r\n",
            "4\r\n",
            "rue}\r\n",
            "0\r\n",
            "\r\n"
        );
        let mut reader = BufReader::new(raw.as_bytes());
        let mut sink = Vec::<u8>::new();
        let req = read_http_request(&mut reader, Some(&mut sink), &HttpLimits::default(), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(req.method, HttpMethod::Post);
        assert_eq!(req.path, "/api/v1/tasks");
        assert_eq!(req.query.get_bool("dry_run").unwrap(), Some(true));
        assert_eq!(req.cookies.get("sid"), Some("tok_123"));
        assert_eq!(req.body_str().unwrap(), "{\"ok\":true}");
    }
}
