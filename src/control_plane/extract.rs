//! Typed HTTP request extractors, cursor/offset pagination codecs, ETag static
//! asset responders, and structured JSON response envelopes.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::control_plane::error::{ControlPlaneError, CpResult, HttpStatus, now_epoch_ms};
use crate::control_plane::http::{HttpRequest, HttpResponse, IntoResponse, QueryParams};

/// Role hierarchy enforced by the Control Plane RBAC guard (`Viewer < Operator < Admin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessRole {
    Viewer = 1,
    Operator = 2,
    Admin = 3,
}

impl AccessRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "viewer" | "read" | "readonly" => Some(Self::Viewer),
            "operator" | "write" => Some(Self::Operator),
            "admin" | "owner" | "root" => Some(Self::Admin),
            _ => None,
        }
    }

    pub fn satisfies(self, required: Self) -> bool {
        (self as u8) >= (required as u8)
    }
}

/// Endpoint authentication policy declared on route descriptors and enforced by middleware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "min_role", rename_all = "snake_case")]
pub enum AuthPolicy {
    Public,
    RequireRole(AccessRole),
}

impl AuthPolicy {
    pub const fn is_public(self) -> bool {
        matches!(self, Self::Public)
    }

    pub const fn required_role(self) -> Option<AccessRole> {
        match self {
            Self::Public => None,
            Self::RequireRole(role) => Some(role),
        }
    }
}

/// Mechanism through which the current request principal authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethodKind {
    BearerApiKey,
    HmacBearerToken,
    HmacSessionCookie,
    LoopbackImplicit,
}

/// Verified security principal attached to `RequestContext` by the auth middleware.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPrincipal {
    pub subject: String,
    pub role: AccessRole,
    pub scopes: Vec<String>,
    pub token_id: String,
    pub csrf_nonce: Option<String>,
    pub method: AuthMethodKind,
    pub issued_at_ms: i64,
    pub expires_at_ms: Option<i64>,
}

impl AuthPrincipal {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.role == AccessRole::Admin
            || self
                .scopes
                .iter()
                .any(|s| s == "*" || s.eq_ignore_ascii_case(scope))
    }
}

/// Extracted route path parameters (`:id`, `*path`) captured during radix-tree matching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathParams {
    values: BTreeMap<String, String>,
}

impl PathParams {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.values.insert(name.into(), value.into());
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn require_str(&self, name: &str) -> CpResult<&str> {
        self.get(name).filter(|s| !s.is_empty()).ok_or_else(|| {
            ControlPlaneError::single_violation(
                name,
                "missing_path_param",
                format!("required path parameter `{name}` is missing"),
            )
        })
    }

    pub fn require_parsed<T: FromStr>(&self, name: &str) -> CpResult<T> {
        let raw = self.require_str(name)?;
        raw.parse::<T>().map_err(|_| {
            ControlPlaneError::single_violation(
                name,
                "invalid_path_param",
                format!("invalid path parameter `{name}` value `{raw}`"),
            )
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// Sort direction for SQLite and in-memory list projections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    pub const fn sql_keyword(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}

/// Validated sort field + direction extracted from `?sort=created_at:desc` or `?sort=-created_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortSpec {
    pub field: String,
    pub direction: SortDirection,
}

/// Opaque keyset pagination cursor encoded as URL-safe Base64 JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorToken {
    pub offset: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_ts_ms: Option<i64>,
}

impl CursorToken {
    pub fn from_offset(offset: usize) -> Self {
        Self {
            offset,
            anchor_id: None,
            anchor_ts_ms: None,
        }
    }

    pub fn with_anchor(mut self, id: impl Into<String>, ts_ms: i64) -> Self {
        self.anchor_id = Some(id.into());
        self.anchor_ts_ms = Some(ts_ms);
        self
    }

    pub fn encode(&self) -> String {
        let json_bytes = serde_json::to_vec(self).unwrap_or_default();
        URL_SAFE_NO_PAD.encode(json_bytes)
    }

    pub fn decode(raw: &str) -> CpResult<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(raw.trim()).map_err(|_| {
            ControlPlaneError::single_violation(
                "cursor",
                "invalid_cursor",
                "pagination cursor is not valid base64url",
            )
        })?;
        serde_json::from_slice(&bytes).map_err(|_| {
            ControlPlaneError::single_violation(
                "cursor",
                "malformed_cursor",
                "pagination cursor payload is malformed",
            )
        })
    }
}

/// Unified pagination parameters extracted from query strings (`?limit=50&offset=0` or `?cursor=...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRequest {
    pub limit: usize,
    pub offset: usize,
    pub cursor: Option<CursorToken>,
}

impl PageRequest {
    pub fn slice_vec<T: Clone>(&self, all: &[T]) -> (Vec<T>, PageMeta) {
        let total = all.len();
        let start = self.offset.min(total);
        let end = start.saturating_add(self.limit).min(total);
        let items = all[start..end].to_vec();
        let has_more = end < total;
        let next_cursor = if has_more {
            Some(CursorToken::from_offset(end).encode())
        } else {
            None
        };
        let meta = PageMeta {
            limit: self.limit,
            offset: self.offset,
            returned: items.len(),
            total_estimate: Some(total as u64),
            has_more,
            next_cursor,
        };
        (items, meta)
    }
}

/// Pagination metadata returned inside `PaginatedEnvelope<T>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageMeta {
    pub limit: usize,
    pub offset: usize,
    pub returned: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_estimate: Option<u64>,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Handler execution context carrying the parsed request, route params, auth principal, and shared state.
pub struct RequestContext<S> {
    pub request: HttpRequest,
    pub params: PathParams,
    pub principal: Option<AuthPrincipal>,
    pub matched_route: String,
    pub route_policy: AuthPolicy,
    pub state: Arc<S>,
}

impl<S> RequestContext<S> {
    pub fn new(request: HttpRequest, state: Arc<S>) -> Self {
        Self {
            request,
            params: PathParams::new(),
            principal: None,
            matched_route: String::new(),
            route_policy: AuthPolicy::Public,
            state,
        }
    }

    pub fn request_id(&self) -> &str {
        &self.request.request_id
    }

    pub fn client_ip_key(&self) -> String {
        self.request
            .peer_addr
            .map(|addr| addr.ip().to_string())
            .unwrap_or_else(|| "loopback".to_string())
    }

    pub fn require_principal(&self) -> CpResult<&AuthPrincipal> {
        self.principal.as_ref().ok_or_else(|| {
            ControlPlaneError::unauthorized("authentication required for this endpoint")
        })
    }

    pub fn require_role(&self, role: AccessRole) -> CpResult<&AuthPrincipal> {
        let principal = self.require_principal()?;
        if !principal.role.satisfies(role) {
            return Err(ControlPlaneError::insufficient_scope(role.as_str()));
        }
        Ok(principal)
    }

    pub fn path_param(&self, name: &str) -> CpResult<&str> {
        self.params.require_str(name)
    }

    pub fn path_param_parsed<T: FromStr>(&self, name: &str) -> CpResult<T> {
        self.params.require_parsed(name)
    }

    /// Validates `Content-Type: application/json` and deserializes the JSON body into `T`.
    pub fn json<T: DeserializeOwned>(&self) -> CpResult<T> {
        let ct = self.request.headers.content_type();
        match ct {
            Some(mime)
                if mime.eq_ignore_ascii_case("application/json")
                    || mime.to_ascii_lowercase().ends_with("+json") => {}
            other => {
                return Err(ControlPlaneError::unsupported_media_type(
                    "application/json",
                    other,
                ));
            }
        }
        if self.request.body.is_empty() {
            return Err(ControlPlaneError::malformed_json(
                "expected JSON request body, received empty payload",
            ));
        }
        serde_json::from_slice::<T>(&self.request.body).map_err(ControlPlaneError::from)
    }

    /// Parses optional JSON body; returns `T::default()` if the body is empty.
    pub fn json_or_default<T: DeserializeOwned + Default>(&self) -> CpResult<T> {
        if self.request.body.is_empty() {
            return Ok(T::default());
        }
        self.json::<T>()
    }

    /// Parses `application/x-www-form-urlencoded` request bodies.
    pub fn form_urlencoded(&self) -> CpResult<QueryParams> {
        let ct = self.request.headers.content_type();
        if !matches!(ct, Some(m) if m.eq_ignore_ascii_case("application/x-www-form-urlencoded")) {
            return Err(ControlPlaneError::unsupported_media_type(
                "application/x-www-form-urlencoded",
                ct,
            ));
        }
        let body_str = self.request.body_str()?;
        Ok(QueryParams::parse(body_str))
    }

    /// Extracts validated pagination parameters (`limit`, `offset`, `cursor`).
    pub fn pagination(&self, default_limit: usize, max_limit: usize) -> CpResult<PageRequest> {
        let raw_limit = self
            .request
            .query
            .get_parsed::<usize>("limit")?
            .unwrap_or(default_limit);
        if raw_limit == 0 || raw_limit > max_limit {
            return Err(ControlPlaneError::single_violation(
                "limit",
                "out_of_range",
                format!("limit must be between 1 and {max_limit}, got {raw_limit}"),
            ));
        }

        if let Some(raw_cursor) = self.request.query.get("cursor")
            && !raw_cursor.trim().is_empty()
        {
            let token = CursorToken::decode(raw_cursor)?;
            return Ok(PageRequest {
                limit: raw_limit,
                offset: token.offset,
                cursor: Some(token),
            });
        }

        let offset = self
            .request
            .query
            .get_parsed::<usize>("offset")?
            .unwrap_or(0);
        Ok(PageRequest {
            limit: raw_limit,
            offset,
            cursor: None,
        })
    }

    /// Extracts a whitelist-validated sort column and direction (`?sort=updated_at:desc` or `-updated_at`).
    pub fn sort_spec(
        &self,
        allowed_fields: &[&str],
        default_field: &str,
        default_desc: bool,
    ) -> CpResult<SortSpec> {
        let Some(raw) = self.request.query.get("sort").filter(|s| !s.is_empty()) else {
            return Ok(SortSpec {
                field: default_field.to_string(),
                direction: if default_desc {
                    SortDirection::Desc
                } else {
                    SortDirection::Asc
                },
            });
        };

        let (candidate, dir) = if let Some(stripped) = raw.strip_prefix('-') {
            (stripped, SortDirection::Desc)
        } else if let Some(stripped) = raw.strip_prefix('+') {
            (stripped, SortDirection::Asc)
        } else if let Some((f, d)) = raw.split_once(':') {
            let parsed_dir = match d.to_ascii_lowercase().as_str() {
                "asc" => SortDirection::Asc,
                "desc" => SortDirection::Desc,
                _ => {
                    return Err(ControlPlaneError::single_violation(
                        "sort",
                        "invalid_sort_direction",
                        format!("sort direction must be `asc` or `desc`, got `{d}`"),
                    ));
                }
            };
            (f, parsed_dir)
        } else {
            (raw, SortDirection::Asc)
        };

        let matched = allowed_fields
            .iter()
            .find(|&&f| f.eq_ignore_ascii_case(candidate))
            .copied()
            .ok_or_else(|| {
                ControlPlaneError::single_violation(
                    "sort",
                    "unsupported_sort_field",
                    format!(
                        "unsupported sort field `{candidate}`; allowed: {}",
                        allowed_fields.join(", ")
                    ),
                )
            })?;

        Ok(SortSpec {
            field: matched.to_string(),
            direction: dir,
        })
    }
}

/// Standard JSON success response wrapper (`{ ok: true, data, request_id, timestamp_ms }`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiEnvelope<T> {
    pub ok: bool,
    pub data: T,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub timestamp_ms: i64,
}

impl<T: Serialize> ApiEnvelope<T> {
    pub fn new(data: T, request_id: impl Into<String>) -> Self {
        Self {
            ok: true,
            data,
            request_id: Some(request_id.into()),
            timestamp_ms: now_epoch_ms(),
        }
    }

    pub fn into_status_response(self, status: HttpStatus) -> CpResult<HttpResponse> {
        HttpResponse::json(status, &self)
    }
}

impl<T: Serialize> IntoResponse for ApiEnvelope<T> {
    fn into_response(self) -> HttpResponse {
        match HttpResponse::json(HttpStatus::OK, &self) {
            Ok(resp) => resp,
            Err(err) => err.into_response(),
        }
    }
}

/// Standard `201 Created` JSON responder with optional `Location` header.
pub struct CreatedEnvelope<T> {
    pub envelope: ApiEnvelope<T>,
    pub location: Option<String>,
}

impl<T: Serialize> CreatedEnvelope<T> {
    pub fn new(data: T, request_id: impl Into<String>, location: Option<String>) -> Self {
        Self {
            envelope: ApiEnvelope::new(data, request_id),
            location,
        }
    }
}

impl<T: Serialize> IntoResponse for CreatedEnvelope<T> {
    fn into_response(self) -> HttpResponse {
        match HttpResponse::json(HttpStatus::CREATED, &self.envelope) {
            Ok(mut resp) => {
                if let Some(loc) = self.location {
                    resp.headers.insert("Location", loc);
                }
                resp
            }
            Err(err) => err.into_response(),
        }
    }
}

/// Standard paginated list JSON envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaginatedEnvelope<T> {
    pub ok: bool,
    pub items: Vec<T>,
    pub page: PageMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub timestamp_ms: i64,
}

impl<T: Serialize> PaginatedEnvelope<T> {
    pub fn new(items: Vec<T>, page: PageMeta, request_id: impl Into<String>) -> Self {
        Self {
            ok: true,
            items,
            page,
            request_id: Some(request_id.into()),
            timestamp_ms: now_epoch_ms(),
        }
    }
}

impl<T: Serialize> IntoResponse for PaginatedEnvelope<T> {
    fn into_response(self) -> HttpResponse {
        match HttpResponse::json(HttpStatus::OK, &self) {
            Ok(resp) => resp,
            Err(err) => err.into_response(),
        }
    }
}

/// Computes a quoted strong SHA-256 ETag (`"sha256-<16hex>"`) for embedded assets & SVG snapshots.
pub fn compute_etag(content: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content);
    let digest = hasher.finalize();
    let hex_prefix: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("\"sha256-{hex_prefix}\"")
}

/// Builds a conditional ETag-aware asset response (`200 OK` or `304 Not Modified`).
pub fn serve_static_asset(
    req: &HttpRequest,
    content_type: &str,
    content: impl Into<Bytes>,
    cache_control: &str,
) -> HttpResponse {
    let bytes = content.into();
    let etag = compute_etag(&bytes);
    if let Some(if_none_match) = req.headers.get("if-none-match") {
        let matched = if_none_match
            .split(',')
            .map(str::trim)
            .any(|candidate| candidate == "*" || candidate == etag);
        if matched {
            return HttpResponse::not_modified(&etag).with_header("Cache-Control", cache_control);
        }
    }
    HttpResponse::bytes(HttpStatus::OK, content_type, bytes)
        .with_header("ETag", etag)
        .with_header("Cache-Control", cache_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::http::HttpMethod;
    use serde_json::json;

    #[test]
    fn cursor_pagination_and_sorting_work() {
        let cursor = CursorToken::from_offset(20).with_anchor("msg_20", 9999);
        let encoded = cursor.encode();
        let req = HttpRequest::synthetic(
            HttpMethod::Get,
            &format!("/api/v1/items?limit=10&cursor={encoded}&sort=-created_at"),
        );
        let ctx = RequestContext::new(req, Arc::new(()));
        let page_req = ctx.pagination(25, 100).unwrap();
        assert_eq!(page_req.limit, 10);
        assert_eq!(page_req.offset, 20);
        assert_eq!(
            page_req.cursor.unwrap().anchor_id.as_deref(),
            Some("msg_20")
        );

        let sort = ctx
            .sort_spec(&["created_at", "title"], "created_at", false)
            .unwrap();
        assert_eq!(sort.field, "created_at");
        assert_eq!(sort.direction, SortDirection::Desc);
    }

    #[test]
    fn json_extractor_enforces_content_type_and_etag_304() {
        let bad_req = HttpRequest::synthetic(HttpMethod::Post, "/api/v1/sessions")
            .with_header("Content-Type", "text/plain")
            .with_body("{\"title\":\"x\"}");
        let bad_ctx = RequestContext::new(bad_req, Arc::new(()));
        assert!(bad_ctx.json::<serde_json::Value>().is_err());

        let good_req = HttpRequest::synthetic(HttpMethod::Post, "/api/v1/sessions")
            .with_json_body(&json!({"title": "demo"}));
        let good_ctx = RequestContext::new(good_req, Arc::new(()));
        let val: serde_json::Value = good_ctx.json().unwrap();
        assert_eq!(val["title"], "demo");

        let asset = Bytes::from_static(b"console.log('studio');");
        let first = serve_static_asset(
            &HttpRequest::synthetic(HttpMethod::Get, "/studio/app.js"),
            "application/javascript",
            asset.clone(),
            "public, max-age=60",
        );
        let etag = first.headers.get("etag").unwrap().to_string();
        let second = serve_static_asset(
            &HttpRequest::synthetic(HttpMethod::Get, "/studio/app.js")
                .with_header("If-None-Match", &etag),
            "application/javascript",
            asset,
            "public, max-age=60",
        );
        assert_eq!(second.status, HttpStatus::NOT_MODIFIED);
    }
}
