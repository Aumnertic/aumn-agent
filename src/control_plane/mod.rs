//! Local Web Control Plane Server, Mission Control REST/SSE API & Embedded Studio UI.
//!
//! Built directly on `tokio::net::TcpListener` with zero external web-framework runtime
//! dependencies, providing HTTP/1.1 keep-alive & chunked framing, Server-Sent Events
//! (`text/event-stream`) with `Last-Event-ID` ring-buffer replay, HMAC-SHA256 session
//! & bearer authentication, CSRF and DNS-rebinding/Origin guards, rate limiting,
//! OpenAPI 3.1.0 specification auto-generation, and SQLite-backed Mission Control APIs.

#![forbid(unsafe_code)]

pub mod approvals;
pub mod cli_admin;
pub mod client;
pub mod config_editor;
pub mod dag_svg;
pub mod error;
pub mod extract;
pub mod http;
pub mod memory_graph;
pub mod openapi;
pub mod router;
pub mod schedules;
pub mod security;
pub mod server;
pub mod sessions;
pub mod sse;
pub mod storage;
pub mod studio_assets;
pub mod studio_ui;
pub mod tasks;
pub mod traces_finops;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::control_plane::error::{
    ControlPlaneError, CpResult, ErrorCode, FieldViolation, HttpStatus, ProblemDetails,
    now_epoch_ms,
};
pub use crate::control_plane::extract::{
    AccessRole, ApiEnvelope, AuthMethodKind, AuthPolicy, AuthPrincipal, CreatedEnvelope,
    CursorToken, PageMeta, PageRequest, PaginatedEnvelope, PathParams, RequestContext,
};
pub use crate::control_plane::http::{
    CookieJar, Headers, HttpLimits, HttpMethod, HttpRequest, HttpResponse, HttpVersion,
    IntoResponse, QueryParams, ResponseBody, SameSite, SetCookie,
};
use crate::control_plane::openapi::{
    OpenApiDocument, OpenApiSchemaRegistry, generate_openapi_spec,
};
pub use crate::control_plane::router::{
    Middleware, Next, ParamDoc, ParamScalarType, RouteDescriptor, Router,
};
pub use crate::control_plane::security::{
    CSRF_COOKIE_NAME, HasSecurityManager, IssuedSession, RateLimitDecision, RateLimiter,
    SESSION_COOKIE_NAME, SecurityConfig, SecurityManager, SecurityMiddleware, SignedTokenClaims,
    StaticApiKey,
};
pub use crate::control_plane::server::{
    RunningControlPlane, ServerConfig, ServerMetrics, bind_and_serve,
};
pub use crate::control_plane::sse::{
    SseEvent, SseHub, SseHubConfig, SseHubStats, TopicMatcher, TopicPattern,
};
pub use crate::control_plane::storage::{ControlPlaneStore, MissionControlOverview};

/// Top-level configuration for the local Mission Control & Studio server.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ControlPlaneConfig {
    pub instance_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlite_path: Option<PathBuf>,
    pub seed_welcome_data: bool,
    pub server: ServerConfig,
    pub security: SecurityConfig,
    pub sse: SseHubConfig,
}

impl ControlPlaneConfig {
    pub fn loopback_with_secret(secret: impl AsRef<[u8]>) -> Self {
        Self {
            instance_name: "aumn-mission-control".to_string(),
            sqlite_path: None,
            seed_welcome_data: true,
            server: ServerConfig::ephemeral_loopback(),
            security: SecurityConfig::default().with_deterministic_secret(secret),
            sse: SseHubConfig::default(),
        }
    }
}

/// Shared Control Plane runtime state accessible to all REST, SSE, and Studio handlers.
pub struct ControlPlaneState {
    pub config: ControlPlaneConfig,
    pub store: ControlPlaneStore,
    pub security: Arc<SecurityManager>,
    pub sse_hub: SseHub,
    pub metrics: Arc<ServerMetrics>,
    pub openapi_registry: RwLock<OpenApiSchemaRegistry>,
    pub openapi_document: RwLock<Option<Arc<OpenApiDocument>>>,
    pub started_at_ms: i64,
}

impl ControlPlaneState {
    pub fn new(config: ControlPlaneConfig) -> CpResult<Self> {
        let store = match &config.sqlite_path {
            Some(path) => ControlPlaneStore::open_file(path)?,
            None => ControlPlaneStore::open_in_memory()?,
        };
        if config.seed_welcome_data {
            let _ = store.seed_welcome_session_if_empty()?;
        }
        Self::with_store(config, store)
    }

    pub fn with_store(mut config: ControlPlaneConfig, store: ControlPlaneStore) -> CpResult<Self> {
        if config.instance_name.trim().is_empty() {
            config.instance_name = "aumn-mission-control".to_string();
        }
        let security = Arc::new(SecurityManager::new(config.security.clone()));
        let sse_hub = SseHub::new(config.sse);
        let metrics = Arc::new(ServerMetrics::new(config.server.audit_log_capacity));
        let mut registry = OpenApiSchemaRegistry::new();
        sessions::register_session_schemas(&mut registry);
        tasks::register_task_schemas(&mut registry);
        schedules::register_schedule_schemas(&mut registry);
        approvals::register_approval_schemas(&mut registry);
        dag_svg::register_dag_schemas(&mut registry);
        memory_graph::register_memory_schemas(&mut registry);
        traces_finops::register_traces_finops_schemas(&mut registry);
        config_editor::register_config_editor_schemas(&mut registry);
        studio_ui::register_studio_ui_schemas(&mut registry);

        Ok(Self {
            config,
            store,
            security,
            sse_hub,
            metrics,
            openapi_registry: RwLock::new(registry),
            openapi_document: RwLock::new(None),
            started_at_ms: now_epoch_ms(),
        })
    }

    pub fn uptime_ms(&self) -> i64 {
        (now_epoch_ms() - self.started_at_ms).max(0)
    }

    pub fn register_openapi_schema(&self, name: impl Into<String>, schema: Value) {
        if let Ok(mut reg) = self.openapi_registry.write() {
            reg.register_schema(name, schema);
        }
    }

    pub fn register_openapi_tag(&self, name: impl Into<String>, description: impl Into<String>) {
        if let Ok(mut reg) = self.openapi_registry.write() {
            reg.register_tag(name, description);
        }
    }

    pub fn error_types_marker() -> (&'static str, &'static str) {
        (
            ErrorCode::BadRequest.as_str(),
            std::any::type_name::<(FieldViolation, ProblemDetails)>(),
        )
    }
}

impl HasSecurityManager for ControlPlaneState {
    fn security_manager(&self) -> &SecurityManager {
        &self.security
    }
}

#[derive(Debug, Clone, Deserialize)]
struct SessionIssuePayload {
    subject: String,
    #[serde(default)]
    role: Option<AccessRole>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct SessionIssueResult {
    token: String,
    csrf_token: String,
    subject: String,
    role: AccessRole,
    scopes: Vec<String>,
    expires_at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct AdminPublishEventPayload {
    topic: String,
    #[serde(default)]
    event_type: Option<String>,
    payload: Value,
}

/// Assembles the full Control Plane router with health, telemetry, overview KPIs,
/// auth, SSE, chat sessions, background tasks, and OpenAPI 3.1.0 routes.
pub fn build_control_plane_router(
    state: &Arc<ControlPlaneState>,
    extra_routes: Option<Router<ControlPlaneState>>,
) -> Router<ControlPlaneState> {
    let mut router: Router<ControlPlaneState> = Router::new();
    router.layer(SecurityMiddleware);

    router
        .get("/api/v1/health", handle_health)
        .operation_id("get_health")
        .summary("Control Plane liveness and SSE heartbeat summary")
        .tag("system")
        .auth(AuthPolicy::Public)
        .response_schema("HealthReport", HttpStatus::OK, "Current health report");

    router
        .get("/api/v1/ready", handle_ready)
        .operation_id("get_readiness")
        .summary("Control Plane readiness check")
        .tag("system")
        .auth(AuthPolicy::Public);

    router
        .get("/api/v1/overview", handle_overview)
        .operation_id("get_mission_control_overview")
        .summary("Aggregated Mission Control KPI counters across sessions, tasks, schedules, and approvals")
        .tag("system")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .get("/api/v1/metrics", handle_metrics)
        .operation_id("get_server_metrics")
        .summary("Detailed HTTP/1.1 connection, latency, and SSE hub telemetry")
        .tag("system")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .get("/api/v1/audit", handle_audit_log)
        .operation_id("list_audit_entries")
        .summary("Inspect recent HTTP request audit records")
        .tag("system")
        .auth(AuthPolicy::RequireRole(AccessRole::Admin))
        .query_param("limit", ParamScalarType::Integer, false, "Maximum entries (1..512)")
        .query_param("min_status", ParamScalarType::Integer, false, "Minimum HTTP status filter");

    router
        .post("/api/v1/auth/session", handle_issue_session)
        .operation_id("issue_auth_session")
        .summary("Issue an HMAC-signed session cookie + CSRF token pair")
        .tag("auth")
        .auth(AuthPolicy::RequireRole(AccessRole::Admin))
        .request_schema("SessionLoginRequest", "Principal identity and requested scopes")
        .response_schema("SessionTokenResponse", HttpStatus::CREATED, "Issued session credentials");

    router
        .get("/api/v1/auth/whoami", handle_whoami)
        .operation_id("get_current_principal")
        .summary("Inspect the authenticated principal, role, and active scopes")
        .tag("auth")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .post("/api/v1/auth/logout", handle_logout)
        .operation_id("revoke_current_session")
        .summary("Revoke the active HMAC session token and clear Studio cookies")
        .tag("auth")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));

    router
        .get("/api/v1/events", handle_sse_stream)
        .operation_id("stream_control_plane_events")
        .summary("Subscribe to live Mission Control Server-Sent Events with Last-Event-ID replay")
        .tag("events")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param(
            "topics",
            ParamScalarType::String,
            false,
            "Comma-separated topic filters (e.g. chat.*,approval.*,task.*)",
        )
        .query_param(
            "last_event_id",
            ParamScalarType::Integer,
            false,
            "Fallback resume event ID when Last-Event-ID header is omitted",
        )
        .sse_stream("SseEvent", "Multiplexed WHATWG EventSource stream");

    router
        .get("/api/v1/events/recent", handle_recent_events)
        .operation_id("list_recent_events")
        .summary("Poll recent buffered events from the SSE replay ring")
        .tag("events")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("topics", ParamScalarType::String, false, "Comma-separated topic patterns")
        .query_param("limit", ParamScalarType::Integer, false, "Maximum events to return");

    router
        .post("/api/v1/events/publish", handle_publish_event)
        .operation_id("publish_custom_event")
        .summary("Broadcast an administrative event to subscribed SSE clients")
        .tag("events")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .get("/api/v1/openapi.json", handle_openapi_spec)
        .operation_id("get_openapi_document")
        .summary("Auto-generated OpenAPI 3.1.0 specification")
        .tag("system")
        .auth(AuthPolicy::Public);

    sessions::register_session_routes(&mut router);
    tasks::register_task_routes(&mut router);
    schedules::register_schedule_routes(&mut router);
    approvals::register_approval_routes(&mut router);
    dag_svg::register_dag_routes(&mut router);
    memory_graph::register_memory_routes(&mut router);
    traces_finops::register_traces_finops_routes(&mut router);
    config_editor::register_config_editor_routes(&mut router);
    studio_ui::register_studio_ui_routes(&mut router);

    if let Some(extra) = extra_routes {
        router.merge(extra);
    }

    refresh_cached_openapi_spec(state, &router);
    router
}

/// Regenerates and caches the OpenAPI 3.1.0 specification from all routes currently on `router`.
pub fn refresh_cached_openapi_spec(
    state: &ControlPlaneState,
    router: &Router<ControlPlaneState>,
) {
    let server_url = format!("http://{}", state.config.server.bind_addr);
    let descriptors = router.descriptors();
    if let Ok(registry) = state.openapi_registry.read() {
        let doc = generate_openapi_spec(&descriptors, &registry, &server_url);
        if let Ok(mut slot) = state.openapi_document.write() {
            *slot = Some(Arc::new(doc));
        }
    }
}

/// Starts the full Control Plane TCP server on `config.server.bind_addr`.
pub async fn start_control_plane(
    config: ControlPlaneConfig,
    extra_routes: Option<Router<ControlPlaneState>>,
) -> CpResult<(Arc<ControlPlaneState>, RunningControlPlane)> {
    let server_cfg = config.server.clone();
    let state = Arc::new(ControlPlaneState::new(config)?);
    let router = Arc::new(build_control_plane_router(&state, extra_routes));
    let metrics = Arc::clone(&state.metrics);
    let running = bind_and_serve(server_cfg, router, Arc::clone(&state), metrics)
        .await
        .map_err(ControlPlaneError::from)?;
    Ok((state, running))
}

async fn handle_health(ctx: RequestContext<ControlPlaneState>) -> ApiEnvelope<Value> {
    let sse = ctx.state.sse_hub.stats();
    let http_snap = ctx.state.metrics.snapshot();
    ApiEnvelope::new(
        json!({
            "status": "healthy",
            "instance": ctx.state.config.instance_name,
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_ms": ctx.state.uptime_ms(),
            "requests_total": http_snap.requests_total,
            "sse": sse,
        }),
        ctx.request_id(),
    )
}

async fn handle_ready(ctx: RequestContext<ControlPlaneState>) -> ApiEnvelope<Value> {
    let has_spec = ctx
        .state
        .openapi_document
        .read()
        .map(|g| g.is_some())
        .unwrap_or(false);
    let db_ok = ctx.state.store.overview_snapshot().is_ok();
    ApiEnvelope::new(
        json!({
            "ready": has_spec && db_ok,
            "subsystems": {
                "http_router": true,
                "sqlite_store": db_ok,
                "sse_hub": true,
                "security_guard": true,
                "openapi_generator": has_spec,
            }
        }),
        ctx.request_id(),
    )
}

async fn handle_overview(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<MissionControlOverview>> {
    let snap = ctx.state.store.overview_snapshot()?;
    Ok(ApiEnvelope::new(snap, ctx.request_id()))
}

async fn handle_metrics(ctx: RequestContext<ControlPlaneState>) -> ApiEnvelope<Value> {
    ApiEnvelope::new(
        json!({
            "uptime_ms": ctx.state.uptime_ms(),
            "http": ctx.state.metrics.snapshot(),
            "sse": ctx.state.sse_hub.stats(),
        }),
        ctx.request_id(),
    )
}

async fn handle_audit_log(ctx: RequestContext<ControlPlaneState>) -> CpResult<ApiEnvelope<Value>> {
    let limit = ctx
        .request
        .query
        .get_parsed::<usize>("limit")?
        .unwrap_or(100);
    let min_status = ctx.request.query.get_parsed::<u16>("min_status")?;
    let entries = ctx.state.metrics.recent_audit_entries(limit, min_status);
    Ok(ApiEnvelope::new(
        json!({
            "count": entries.len(),
            "entries": entries,
        }),
        ctx.request_id(),
    ))
}

async fn handle_issue_session(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<HttpResponse> {
    let body: SessionIssuePayload = ctx.json()?;
    let subject = body.subject.trim();
    if subject.is_empty() {
        return Err(ControlPlaneError::single_violation(
            "subject",
            "empty_subject",
            "session subject cannot be empty",
        ));
    }
    let role = body.role.unwrap_or(AccessRole::Operator);
    let ttl = body
        .ttl_secs
        .unwrap_or(ctx.state.security.config().session_ttl_secs);
    let issued = ctx
        .state
        .security
        .issue_session(subject, role, body.scopes.clone(), Some(ttl));

    let payload = SessionIssueResult {
        token: issued.token.clone(),
        csrf_token: issued.csrf_token.clone(),
        subject: issued.claims.sub.clone(),
        role: issued.claims.role,
        scopes: issued.claims.scopes.clone(),
        expires_at_ms: issued.claims.exp_ms,
    };
    let created = CreatedEnvelope::new(payload, ctx.request_id(), None);
    let resp = crate::control_plane::http::IntoResponse::into_response(created)
        .with_cookie(&issued.session_cookie(ttl))
        .with_cookie(&issued.csrf_cookie(ttl));
    Ok(resp)
}

async fn handle_whoami(ctx: RequestContext<ControlPlaneState>) -> CpResult<ApiEnvelope<Value>> {
    let principal = ctx.require_principal()?;
    Ok(ApiEnvelope::new(
        json!({ "principal": principal }),
        ctx.request_id(),
    ))
}

async fn handle_logout(ctx: RequestContext<ControlPlaneState>) -> CpResult<HttpResponse> {
    let principal = ctx.require_principal()?;
    let exp = principal
        .expires_at_ms
        .unwrap_or_else(|| now_epoch_ms() + 3600_000);
    ctx.state
        .security
        .revoke_token(principal.token_id.clone(), exp);

    let envelope = ApiEnvelope::new(json!({ "revoked": true }), ctx.request_id());
    let resp = envelope
        .into_status_response(HttpStatus::OK)?
        .with_cookie(&SetCookie::clearing(SESSION_COOKIE_NAME))
        .with_cookie(&SetCookie::clearing(CSRF_COOKIE_NAME));
    Ok(resp)
}

async fn handle_sse_stream(ctx: RequestContext<ControlPlaneState>) -> HttpResponse {
    let topics_raw = ctx.request.query.get("topics");
    let matcher = TopicMatcher::parse_csv(topics_raw);
    let last_id = SseHub::parse_last_event_id(
        ctx.request.headers.get("last-event-id"),
        ctx.request.query.get("last_event_id"),
    );
    let stream = ctx.state.sse_hub.subscribe(matcher, last_id);
    HttpResponse::sse(stream)
}

async fn handle_recent_events(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let matcher = TopicMatcher::parse_csv(ctx.request.query.get("topics"));
    let limit = ctx
        .request
        .query
        .get_parsed::<usize>("limit")?
        .unwrap_or(50);
    let events = ctx.state.sse_hub.recent_events(&matcher, limit);
    Ok(ApiEnvelope::new(
        json!({
            "count": events.len(),
            "events": events,
        }),
        ctx.request_id(),
    ))
}

async fn handle_publish_event(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<Value>> {
    let body: AdminPublishEventPayload = ctx.json()?;
    let topic = body.topic.trim();
    if topic.is_empty() {
        return Err(ControlPlaneError::single_violation(
            "topic",
            "empty_topic",
            "event topic must not be empty",
        ));
    }
    let event_type = body.event_type.as_deref().unwrap_or(topic);
    let seq_id = ctx
        .state
        .sse_hub
        .publish_json(topic, event_type, &body.payload);
    Ok(CreatedEnvelope::new(
        json!({
            "event_id": seq_id,
            "topic": topic,
            "event_type": event_type,
        }),
        ctx.request_id(),
        None,
    ))
}

async fn handle_openapi_spec(ctx: RequestContext<ControlPlaneState>) -> CpResult<HttpResponse> {
    let maybe_doc = ctx
        .state
        .openapi_document
        .read()
        .ok()
        .and_then(|g| g.clone());
    let Some(doc) = maybe_doc else {
        return Err(ControlPlaneError::service_unavailable(
            "OpenAPI specification is not initialized",
        ));
    };
    HttpResponse::json(HttpStatus::OK, doc.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn end_to_end_sessions_turns_tasks_and_openapi_routes() {
        let mut cfg = ControlPlaneConfig::loopback_with_secret(b"e2e-control-plane-hmac-secret-32");
        cfg.security = cfg.security.with_api_key(StaticApiKey::from_plaintext(
            "cli_admin",
            "cli-root",
            "adm_secret_token_99",
            AccessRole::Admin,
            vec!["*".to_string()],
        ));

        let state = Arc::new(ControlPlaneState::new(cfg).unwrap());
        let router = build_control_plane_router(&state, None);

        // 1. OpenAPI spec includes /api/v1/sessions and /api/v1/tasks.
        let oa_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Get, "/api/v1/openapi.json")
                    .with_header("Host", "127.0.0.1"),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(oa_resp.status, HttpStatus::OK);
        let oa_json: Value =
            serde_json::from_slice(&oa_resp.body.buffered_bytes().unwrap()).unwrap();
        assert!(oa_json["paths"]["/api/v1/sessions"].is_object());
        assert!(oa_json["paths"]["/api/v1/tasks"].is_object());

        // 2. Issue operator token, create session, run a streaming turn, and fork session.
        let issue_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Post, "/api/v1/auth/session")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", "Bearer adm_secret_token_99")
                    .with_json_body(&json!({
                        "subject": "studio-operator",
                        "role": "operator",
                        "scopes": ["*"]
                    })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(issue_resp.status, HttpStatus::CREATED);
        let issued_json: Value =
            serde_json::from_slice(&issue_resp.body.buffered_bytes().unwrap()).unwrap();
        let bearer_tok = issued_json["data"]["token"].as_str().unwrap().to_string();
        let auth_hdr = format!("Bearer {bearer_tok}");

        let create_sess_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Post, "/api/v1/sessions")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", &auth_hdr)
                    .with_json_body(&json!({
                        "title": "Deploy Investigation",
                        "initial_user_message": "Check background workers"
                    })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(create_sess_resp.status, HttpStatus::CREATED);
        let sess_json: Value =
            serde_json::from_slice(&create_sess_resp.body.buffered_bytes().unwrap()).unwrap();
        let sess_id = sess_json["data"]["session_id"].as_str().unwrap().to_string();

        let start_turn = router
            .dispatch(
                HttpRequest::synthetic(
                    HttpMethod::Post,
                    &format!("/api/v1/sessions/{sess_id}/turns"),
                )
                .with_header("Host", "127.0.0.1")
                .with_header("Authorization", &auth_hdr)
                .with_json_body(&json!({ "prompt": "List queued tasks" })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(start_turn.status, HttpStatus::CREATED);
        let turn_json: Value =
            serde_json::from_slice(&start_turn.body.buffered_bytes().unwrap()).unwrap();
        let turn_id = turn_json["data"]["turn_id"].as_str().unwrap().to_string();

        let complete_turn = router
            .dispatch(
                HttpRequest::synthetic(
                    HttpMethod::Post,
                    &format!("/api/v1/sessions/{sess_id}/turns/{turn_id}/step"),
                )
                .with_header("Host", "127.0.0.1")
                .with_header("Authorization", &auth_hdr)
                .with_json_body(&json!({
                    "kind": "complete",
                    "final_assistant_message": "All 0 workers idle.",
                    "input_tokens_delta": 120,
                    "output_tokens_delta": 45,
                    "cost_micros_delta": 510,
                    "tool_call": {
                        "call_id": "call_1",
                        "tool_name": "task_inspector",
                        "status": "ok",
                        "arguments": {},
                        "duration_ms": 18
                    }
                })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(complete_turn.status, HttpStatus::OK);

        // 3. Enqueue two chained background tasks and verify dependency precondition guard.
        let t1_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Post, "/api/v1/tasks")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", &auth_hdr)
                    .with_json_body(&json!({
                        "kind": "index_memory",
                        "title": "Reindex FTS5 chunks",
                        "priority": 80
                    })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(t1_resp.status, HttpStatus::CREATED);
        let t1_id = serde_json::from_slice::<Value>(&t1_resp.body.buffered_bytes().unwrap())
            .unwrap()["data"]["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        let t2_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Post, "/api/v1/tasks")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", &auth_hdr)
                    .with_json_body(&json!({
                        "kind": "compact_graph",
                        "title": "Compact knowledge graph",
                        "depends_on_task_id": t1_id
                    })),
                Arc::clone(&state),
            )
            .await;
        let t2_id = serde_json::from_slice::<Value>(&t2_resp.body.buffered_bytes().unwrap())
            .unwrap()["data"]["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Claiming t2 before t1 succeeds returns 412 Precondition Failed.
        let premature_claim = router
            .dispatch(
                HttpRequest::synthetic(
                    HttpMethod::Post,
                    &format!("/api/v1/tasks/{t2_id}/claim"),
                )
                .with_header("Host", "127.0.0.1")
                .with_header("Authorization", &auth_hdr),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(premature_claim.status, HttpStatus::PRECONDITION_FAILED);

        // 4. Create cron schedule, trigger it, verify critical-risk approval requires Admin, and render task DAG SVG.
        let sched_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Post, "/api/v1/schedules")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", &auth_hdr)
                    .with_json_body(&json!({
                        "name": "Nightly Memory Compaction",
                        "cron_expr": "30 2 * * *",
                        "timezone": "UTC",
                        "prompt": "Compact episodic memories"
                    })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(sched_resp.status, HttpStatus::CREATED);

        let appr_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Post, "/api/v1/approvals")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", &auth_hdr)
                    .with_json_body(&json!({
                        "tool_name": "shell_exec",
                        "summary": "Clean temp cache",
                        "arguments": { "cmd": "sudo rm -rf /tmp/stale" }
                    })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(appr_resp.status, HttpStatus::CREATED);
        let appr_id = serde_json::from_slice::<Value>(&appr_resp.body.buffered_bytes().unwrap())
            .unwrap()["data"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Operator cannot approve critical-risk request (403 Forbidden), Admin succeeds!
        let op_approve = router
            .dispatch(
                HttpRequest::synthetic(
                    HttpMethod::Post,
                    &format!("/api/v1/approvals/{appr_id}/decide"),
                )
                .with_header("Host", "127.0.0.1")
                .with_header("Authorization", &auth_hdr)
                .with_json_body(&json!({ "action": "approve" })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(op_approve.status, HttpStatus::FORBIDDEN);

        let adm_approve = router
            .dispatch(
                HttpRequest::synthetic(
                    HttpMethod::Post,
                    &format!("/api/v1/approvals/{appr_id}/decide"),
                )
                .with_header("Host", "127.0.0.1")
                .with_header("Authorization", "Bearer adm_secret_token_99")
                .with_json_body(&json!({ "action": "approve", "reason": "verified safe path" })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(adm_approve.status, HttpStatus::OK);

        let dag_svg_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Get, "/api/v1/studio/dag/tasks.svg?theme=dark")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", &auth_hdr),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(dag_svg_resp.status, HttpStatus::OK);
        assert!(
            dag_svg_resp
                .headers
                .content_type()
                .unwrap()
                .contains("image/svg+xml")
        );

        // 5. Studio Inspector: memory graph node + SVG, FinOps summary, and dotted TOML config patch.
        let mem_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Post, "/api/v1/studio/memory/nodes")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", &auth_hdr)
                    .with_json_body(&json!({
                        "kind": "project",
                        "label": "Aumn Studio Control Plane",
                        "content": "Local Web Control Plane with SSE and Sugiyama SVG",
                        "importance": 0.92
                    })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(mem_resp.status, HttpStatus::CREATED);

        let finops_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Get, "/api/v1/studio/finops/summary")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", &auth_hdr),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(finops_resp.status, HttpStatus::OK);

        let patch_cfg_resp = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Patch, "/api/v1/studio/config/toml")
                    .with_header("Host", "127.0.0.1")
                    .with_header("Authorization", "Bearer adm_secret_token_99")
                    .with_json_body(&json!({
                        "patches": { "tracking.context_max_items": 9 },
                        "comment": "Bump tracking context window"
                    })),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(patch_cfg_resp.status, HttpStatus::OK);
    }

    #[tokio::test]
    async fn live_tcp_studio_bundle_typed_client_sse_and_tui_companion() {
        use crate::control_plane::cli_admin::{
            AdminOutputFormat, StudioAdminCommand, execute_admin_command,
        };
        use crate::control_plane::client::ControlPlaneClient;

        let mut cfg = ControlPlaneConfig::loopback_with_secret(b"live-tcp-studio-hmac-secret-32b!");
        cfg.security = cfg.security.with_api_key(StaticApiKey::from_plaintext(
            "cli_root",
            "local-admin",
            "live_admin_key_77",
            AccessRole::Admin,
            vec!["*".to_string()],
        ));

        let (_state, server) = start_control_plane(cfg, None).await.unwrap();
        let client =
            ControlPlaneClient::new(server.local_addr()).with_bearer_token("live_admin_key_77");

        // 1. Verify /studio SSR HTML and /studio/app.js serve zero-CDN assets over live TCP.
        let (st_html, _, html_bytes) = client
            .send_raw(HttpMethod::Get, "/studio?theme=dark", None)
            .await
            .unwrap();
        assert_eq!(st_html, HttpStatus::OK);
        let html_text = String::from_utf8(html_bytes.to_vec()).unwrap();
        assert!(html_text.contains("Mission Control Studio"));
        assert!(!html_text.contains("https://"));

        // 2. Subscribe to live SSE over TCP, create a chat session, and read streamed events.
        let mut sse = client
            .subscribe_sse(Some("chat.*"), None)
            .await
            .unwrap();
        let banner = sse.next_event().await.unwrap().unwrap();
        assert_eq!(banner.event_type, "system.connected");

        let created_sess = client
            .create_session("Live TCP Mission", Some("claude-sonnet-4"), Some("Hello"))
            .await
            .unwrap();
        let live_ev = sse.next_event().await.unwrap().unwrap();
        assert_eq!(live_ev.event_type, "chat.session_created");
        assert!(live_ev.data.contains(&created_sess.session_id));

        // 3. Execute CLI/TUI Dashboard companion command against live TCP server.
        let dash = execute_admin_command(
            &client,
            &StudioAdminCommand::Dashboard { width: 90 },
            AdminOutputFormat::Table,
        )
        .await
        .unwrap();
        assert!(dash.rendered.contains("AUMN MISSION CONTROL TUI"));
        assert!(dash.rendered.contains("Live TCP Mission"));

        server.shutdown().await;
    }
}
