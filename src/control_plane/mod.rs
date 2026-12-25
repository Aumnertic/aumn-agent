//! Local Web Control Plane Server, Mission Control REST/SSE API & Embedded Studio UI.
//!
//! Pure-Tokio async HTTP/1.1 & Server-Sent Events (`text/event-stream`) foundation:
//! - `error`: HTTP status codes, RFC 9457 Problem Details, and structured domain errors
//! - `http`: HTTP/1.1 wire parser, chunked transfer codec, query/cookie jars, and response writer
//! - `extract`: Typed JSON/query/path extractors, RBAC principals, cursor pagination, and ETag assets
//! - `router`: Compressed segment-trie router with `:param`/`*wildcard` matching and middleware chain
//! - `security`: HMAC-SHA256 session/bearer auth, CSRF nonces, DNS-rebinding/Origin guard, rate limiter
//! - `sse`: Multi-topic SSE broadcast hub with `Last-Event-ID` ring-buffer catch-up replay

#![forbid(unsafe_code)]

pub mod error;
pub mod extract;
pub mod http;
pub mod router;
pub mod security;
pub mod sse;

pub use error::{ControlPlaneError, CpResult, ErrorCode, FieldViolation, HttpStatus, ProblemDetails};
pub use extract::{
    AccessRole, ApiEnvelope, AuthMethodKind, AuthPolicy, AuthPrincipal, CreatedEnvelope,
    CursorToken, PageMeta, PageRequest, PaginatedEnvelope, PathParams, RequestContext,
};
pub use http::{
    CookieJar, Headers, HttpLimits, HttpMethod, HttpRequest, HttpResponse, HttpVersion,
    IntoResponse, QueryParams, ResponseBody, SameSite, SetCookie,
};
pub use router::{Middleware, Next, ParamDoc, ParamScalarType, RouteDescriptor, Router};
pub use security::{
    HasSecurityManager, IssuedSession, RateLimitDecision, RateLimiter, SecurityConfig,
    SecurityManager, SecurityMiddleware, SignedTokenClaims, StaticApiKey,
};
pub use sse::{SseEvent, SseHub, SseHubConfig, SseHubStats, TopicMatcher, TopicPattern};
