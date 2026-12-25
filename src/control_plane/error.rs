//! HTTP status codes, RFC 9457 Problem Details, and structured domain errors
//! for the local Mission Control & Studio control plane.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Current UTC timestamp in epoch milliseconds using standard library clock.
pub fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Strongly typed HTTP/1.1 status code with standard RFC 9110 reason phrases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HttpStatus(pub u16);

impl HttpStatus {
    pub const CONTINUE: Self = Self(100);
    pub const OK: Self = Self(200);
    pub const CREATED: Self = Self(201);
    pub const ACCEPTED: Self = Self(202);
    pub const NO_CONTENT: Self = Self(204);
    pub const PARTIAL_CONTENT: Self = Self(206);
    pub const MOVED_PERMANENTLY: Self = Self(301);
    pub const FOUND: Self = Self(302);
    pub const SEE_OTHER: Self = Self(303);
    pub const NOT_MODIFIED: Self = Self(304);
    pub const TEMPORARY_REDIRECT: Self = Self(307);
    pub const PERMANENT_REDIRECT: Self = Self(308);
    pub const BAD_REQUEST: Self = Self(400);
    pub const UNAUTHORIZED: Self = Self(401);
    pub const FORBIDDEN: Self = Self(403);
    pub const NOT_FOUND: Self = Self(404);
    pub const METHOD_NOT_ALLOWED: Self = Self(405);
    pub const NOT_ACCEPTABLE: Self = Self(406);
    pub const REQUEST_TIMEOUT: Self = Self(408);
    pub const CONFLICT: Self = Self(409);
    pub const GONE: Self = Self(410);
    pub const LENGTH_REQUIRED: Self = Self(411);
    pub const PRECONDITION_FAILED: Self = Self(412);
    pub const PAYLOAD_TOO_LARGE: Self = Self(413);
    pub const URI_TOO_LONG: Self = Self(414);
    pub const UNSUPPORTED_MEDIA_TYPE: Self = Self(415);
    pub const UNPROCESSABLE_ENTITY: Self = Self(422);
    pub const LOCKED: Self = Self(423);
    pub const TOO_MANY_REQUESTS: Self = Self(429);
    pub const REQUEST_HEADER_FIELDS_TOO_LARGE: Self = Self(431);
    pub const INTERNAL_SERVER_ERROR: Self = Self(500);
    pub const NOT_IMPLEMENTED: Self = Self(501);
    pub const BAD_GATEWAY: Self = Self(502);
    pub const SERVICE_UNAVAILABLE: Self = Self(503);
    pub const GATEWAY_TIMEOUT: Self = Self(504);

    pub const fn from_u16(code: u16) -> Option<Self> {
        if code >= 100 && code <= 599 {
            Some(Self(code))
        } else {
            None
        }
    }

    pub const fn code(self) -> u16 {
        self.0
    }

    pub const fn is_informational(self) -> bool {
        self.0 >= 100 && self.0 < 200
    }

    pub const fn is_success(self) -> bool {
        self.0 >= 200 && self.0 < 300
    }

    pub const fn is_redirection(self) -> bool {
        self.0 >= 300 && self.0 < 400
    }

    pub const fn is_client_error(self) -> bool {
        self.0 >= 400 && self.0 < 500
    }

    pub const fn is_server_error(self) -> bool {
        self.0 >= 500 && self.0 < 600
    }

    /// Returns false for 1xx, 204 No Content, and 304 Not Modified per RFC 9112.
    pub const fn allows_body(self) -> bool {
        !self.is_informational() && self.0 != 204 && self.0 != 304
    }

    pub const fn reason_phrase(self) -> &'static str {
        match self.0 {
            100 => "Continue",
            200 => "OK",
            201 => "Created",
            202 => "Accepted",
            204 => "No Content",
            206 => "Partial Content",
            301 => "Moved Permanently",
            302 => "Found",
            303 => "See Other",
            304 => "Not Modified",
            307 => "Temporary Redirect",
            308 => "Permanent Redirect",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            406 => "Not Acceptable",
            408 => "Request Timeout",
            409 => "Conflict",
            410 => "Gone",
            411 => "Length Required",
            412 => "Precondition Failed",
            413 => "Content Too Large",
            414 => "URI Too Long",
            415 => "Unsupported Media Type",
            422 => "Unprocessable Content",
            423 => "Locked",
            429 => "Too Many Requests",
            431 => "Request Header Fields Too Large",
            500 => "Internal Server Error",
            501 => "Not Implemented",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            _ => "Status",
        }
    }
}

impl fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.0, self.reason_phrase())
    }
}

/// Stable machine-readable error taxonomy across all Control Plane endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    ValidationFailed,
    MalformedJson,
    UnsupportedMediaType,
    PayloadTooLarge,
    HeaderTooLarge,
    Unauthorized,
    InvalidToken,
    ExpiredToken,
    RevokedToken,
    InsufficientScope,
    CsrfMismatch,
    OriginForbidden,
    HostForbidden,
    LoopbackRequired,
    NotFound,
    MethodNotAllowed,
    Conflict,
    PreconditionFailed,
    ResourceLocked,
    RateLimited,
    DatabaseError,
    UpstreamError,
    Timeout,
    ServiceUnavailable,
    InternalError,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::ValidationFailed => "validation_failed",
            Self::MalformedJson => "malformed_json",
            Self::UnsupportedMediaType => "unsupported_media_type",
            Self::PayloadTooLarge => "payload_too_large",
            Self::HeaderTooLarge => "header_too_large",
            Self::Unauthorized => "unauthorized",
            Self::InvalidToken => "invalid_token",
            Self::ExpiredToken => "expired_token",
            Self::RevokedToken => "revoked_token",
            Self::InsufficientScope => "insufficient_scope",
            Self::CsrfMismatch => "csrf_mismatch",
            Self::OriginForbidden => "origin_forbidden",
            Self::HostForbidden => "host_forbidden",
            Self::LoopbackRequired => "loopback_required",
            Self::NotFound => "not_found",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::Conflict => "conflict",
            Self::PreconditionFailed => "precondition_failed",
            Self::ResourceLocked => "resource_locked",
            Self::RateLimited => "rate_limited",
            Self::DatabaseError => "database_error",
            Self::UpstreamError => "upstream_error",
            Self::Timeout => "timeout",
            Self::ServiceUnavailable => "service_unavailable",
            Self::InternalError => "internal_error",
        }
    }

    pub fn problem_type_uri(self) -> String {
        format!("urn:aumn-agent:problem:{}", self.as_str())
    }

    pub const fn default_status(self) -> HttpStatus {
        match self {
            Self::BadRequest => HttpStatus::BAD_REQUEST,
            Self::ValidationFailed => HttpStatus::UNPROCESSABLE_ENTITY,
            Self::MalformedJson => HttpStatus::BAD_REQUEST,
            Self::UnsupportedMediaType => HttpStatus::UNSUPPORTED_MEDIA_TYPE,
            Self::PayloadTooLarge => HttpStatus::PAYLOAD_TOO_LARGE,
            Self::HeaderTooLarge => HttpStatus::REQUEST_HEADER_FIELDS_TOO_LARGE,
            Self::Unauthorized | Self::InvalidToken | Self::ExpiredToken | Self::RevokedToken => {
                HttpStatus::UNAUTHORIZED
            }
            Self::InsufficientScope
            | Self::CsrfMismatch
            | Self::OriginForbidden
            | Self::HostForbidden
            | Self::LoopbackRequired => HttpStatus::FORBIDDEN,
            Self::NotFound => HttpStatus::NOT_FOUND,
            Self::MethodNotAllowed => HttpStatus::METHOD_NOT_ALLOWED,
            Self::Conflict => HttpStatus::CONFLICT,
            Self::PreconditionFailed => HttpStatus::PRECONDITION_FAILED,
            Self::ResourceLocked => HttpStatus::LOCKED,
            Self::RateLimited => HttpStatus::TOO_MANY_REQUESTS,
            Self::DatabaseError | Self::InternalError => HttpStatus::INTERNAL_SERVER_ERROR,
            Self::UpstreamError => HttpStatus::BAD_GATEWAY,
            Self::Timeout => HttpStatus::GATEWAY_TIMEOUT,
            Self::ServiceUnavailable => HttpStatus::SERVICE_UNAVAILABLE,
        }
    }

    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::Timeout | Self::ServiceUnavailable | Self::UpstreamError
        )
    }
}

/// Field-level validation failure embedded inside `ProblemDetails::violations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldViolation {
    pub field: String,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_value: Option<Value>,
}

impl FieldViolation {
    pub fn new(
        field: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            field: field.into(),
            code: code.into(),
            message: message.into(),
            rejected_value: None,
        }
    }

    pub fn with_rejected_value(mut self, value: Value) -> Self {
        self.rejected_value = Some(value);
        self
    }
}

/// RFC 9457 Problem Details envelope (`application/problem+json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemDetails {
    #[serde(rename = "type")]
    pub problem_type: String,
    pub title: String,
    pub status: u16,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    pub error_code: ErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub timestamp_ms: i64,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<FieldViolation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, Value>,
}

/// Rich domain error returned by routers, extractors, security guards, and controllers.
#[derive(Debug, Clone)]
pub struct ControlPlaneError {
    pub code: ErrorCode,
    pub status: HttpStatus,
    pub message: String,
    pub instance: Option<String>,
    pub request_id: Option<String>,
    pub retry_after_secs: Option<u64>,
    pub violations: Vec<FieldViolation>,
    pub headers: Vec<(String, String)>,
    pub extensions: BTreeMap<String, Value>,
}

pub type CpResult<T> = std::result::Result<T, ControlPlaneError>;

impl ControlPlaneError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status: code.default_status(),
            code,
            message: message.into(),
            instance: None,
            request_id: None,
            retry_after_secs: None,
            violations: Vec::new(),
            headers: Vec::new(),
            extensions: BTreeMap::new(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::BadRequest, message)
    }

    pub fn validation(message: impl Into<String>, violations: Vec<FieldViolation>) -> Self {
        let mut err = Self::new(ErrorCode::ValidationFailed, message);
        err.violations = violations;
        err
    }

    pub fn single_violation(
        field: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let msg_str = message.into();
        Self::validation(
            format!("request validation failed: {msg_str}"),
            vec![FieldViolation::new(field, code, msg_str)],
        )
    }

    pub fn malformed_json(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MalformedJson, message)
    }

    pub fn unsupported_media_type(expected: &str, actual: Option<&str>) -> Self {
        let found = actual.unwrap_or("<missing>");
        Self::new(
            ErrorCode::UnsupportedMediaType,
            format!("expected Content-Type `{expected}`, received `{found}`"),
        )
    }

    pub fn payload_too_large(limit_bytes: usize) -> Self {
        Self::new(
            ErrorCode::PayloadTooLarge,
            format!("request payload exceeds configured limit of {limit_bytes} bytes"),
        )
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthorized, message)
            .with_header("WWW-Authenticate", "Bearer realm=\"aumn-control-plane\"")
    }

    pub fn invalid_token(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidToken, message)
            .with_header("WWW-Authenticate", "Bearer error=\"invalid_token\"")
    }

    pub fn expired_token(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ExpiredToken, message)
            .with_header("WWW-Authenticate", "Bearer error=\"invalid_token\", error_description=\"expired\"")
    }

    pub fn revoked_token() -> Self {
        Self::new(ErrorCode::RevokedToken, "session or bearer token has been revoked")
            .with_header("WWW-Authenticate", "Bearer error=\"invalid_token\"")
    }

    pub fn insufficient_scope(required: &str) -> Self {
        Self::new(
            ErrorCode::InsufficientScope,
            format!("authenticated principal lacks required role or scope `{required}`"),
        )
    }

    pub fn csrf_mismatch(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::CsrfMismatch, message)
    }

    pub fn origin_forbidden(origin: &str) -> Self {
        Self::new(
            ErrorCode::OriginForbidden,
            format!("cross-origin request from `{origin}` denied by local security policy"),
        )
    }

    pub fn host_forbidden(host: &str) -> Self {
        Self::new(
            ErrorCode::HostForbidden,
            format!("Host header `{host}` failed DNS-rebinding guard"),
        )
    }

    pub fn loopback_required(peer: &str) -> Self {
        Self::new(
            ErrorCode::LoopbackRequired,
            format!("remote peer `{peer}` rejected because loopback-only mode is active"),
        )
    }

    pub fn not_found(resource: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, format!("{} not found", resource.into()))
    }

    pub fn method_not_allowed(method: &str, path: &str, allowed: &[&str]) -> Self {
        let allow_csv = allowed.join(", ");
        Self::new(
            ErrorCode::MethodNotAllowed,
            format!("HTTP method {method} is not supported for `{path}` (allowed: {allow_csv})"),
        )
        .with_header("Allow", allow_csv)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    pub fn precondition_failed(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PreconditionFailed, message)
    }

    pub fn rate_limited(retry_after_secs: u64, limit: u32) -> Self {
        let secs = retry_after_secs.max(1);
        let mut err = Self::new(
            ErrorCode::RateLimited,
            format!("rate limit of {limit} requests exceeded; retry after {secs}s"),
        );
        err.retry_after_secs = Some(secs);
        err.with_header("Retry-After", secs.to_string())
    }

    pub fn database(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DatabaseError, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Timeout, message)
    }

    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ServiceUnavailable, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InternalError, message)
    }

    pub fn with_status(mut self, status: HttpStatus) -> Self {
        self.status = status;
        self
    }

    pub fn with_instance(mut self, instance: impl Into<String>) -> Self {
        self.instance = Some(instance.into());
        self
    }

    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_extension(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extensions.insert(key.into(), value);
        self
    }

    pub fn to_problem_details(
        &self,
        fallback_request_id: Option<&str>,
        fallback_instance: Option<&str>,
    ) -> ProblemDetails {
        ProblemDetails {
            problem_type: self.code.problem_type_uri(),
            title: self.status.reason_phrase().to_string(),
            status: self.status.code(),
            detail: self.message.clone(),
            instance: self
                .instance
                .clone()
                .or_else(|| fallback_instance.map(str::to_string)),
            error_code: self.code,
            request_id: self
                .request_id
                .clone()
                .or_else(|| fallback_request_id.map(str::to_string)),
            timestamp_ms: now_epoch_ms(),
            retryable: self.code.is_retryable(),
            retry_after_secs: self.retry_after_secs,
            violations: self.violations.clone(),
            extensions: self.extensions.clone(),
        }
    }
}

impl fmt::Display for ControlPlaneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{} {}] {}",
            self.status.code(),
            self.code.as_str(),
            self.message
        )
    }
}

impl std::error::Error for ControlPlaneError {}

impl From<anyhow::Error> for ControlPlaneError {
    fn from(err: anyhow::Error) -> Self {
        Self::internal(err.to_string())
    }
}

impl From<serde_json::Error> for ControlPlaneError {
    fn from(err: serde_json::Error) -> Self {
        Self::malformed_json(format!(
            "JSON syntax/schema error at line {}, column {}: {}",
            err.line(),
            err.column(),
            err
        ))
    }
}

impl From<rusqlite::Error> for ControlPlaneError {
    fn from(err: rusqlite::Error) -> Self {
        Self::database(format!("sqlite query failed: {err}"))
    }
}

impl From<std::io::Error> for ControlPlaneError {
    fn from(err: std::io::Error) -> Self {
        Self::internal(format!("I/O failure: {err}"))
    }
}
