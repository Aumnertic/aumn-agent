//! OpenAPI 3.1.0 specification auto-generator inspecting registered router
//! descriptors, parameter schemas, RBAC security requirements, and domain models.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::control_plane::extract::AuthPolicy;
use crate::control_plane::http::HttpMethod;
use crate::control_plane::router::{ParamDoc, RouteDescriptor};
use crate::control_plane::security::{CSRF_HEADER_NAME, SESSION_COOKIE_NAME};

pub const OPENAPI_VERSION_3_1: &str = "3.1.0";
pub const JSON_SCHEMA_DIALECT_2020_12: &str = "https://json-schema.org/draft/2020-12/schema";

/// Top-level OpenAPI 3.1.0 document serializable directly as `/api/v1/openapi.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiDocument {
    pub openapi: String,
    #[serde(rename = "jsonSchemaDialect")]
    pub json_schema_dialect: String,
    pub info: OpenApiInfo,
    pub servers: Vec<OpenApiServer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<OpenApiTag>,
    pub paths: BTreeMap<String, OpenApiPathItem>,
    pub components: OpenApiComponents,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiInfo {
    pub title: String,
    pub version: String,
    pub summary: String,
    pub description: String,
    pub license: OpenApiLicense,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiLicense {
    pub name: String,
    pub identifier: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiServer {
    pub url: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiTag {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenApiPathItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub get: Option<OpenApiOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post: Option<OpenApiOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub put: Option<OpenApiOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<OpenApiOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete: Option<OpenApiOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<OpenApiOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<OpenApiOperation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiOperation {
    #[serde(rename = "operationId")]
    pub operation_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<OpenApiParameter>,
    #[serde(
        rename = "requestBody",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub request_body: Option<OpenApiRequestBody>,
    pub responses: BTreeMap<String, OpenApiResponse>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub security: Vec<BTreeMap<String, Vec<String>>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deprecated: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiParameter {
    pub name: String,
    #[serde(rename = "in")]
    pub location: String,
    pub required: bool,
    pub description: String,
    pub schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiRequestBody {
    pub required: bool,
    pub description: String,
    pub content: BTreeMap<String, OpenApiMediaType>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiResponse {
    pub description: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub content: BTreeMap<String, OpenApiMediaType>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenApiMediaType {
    pub schema: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenApiComponents {
    #[serde(rename = "securitySchemes")]
    pub security_schemes: BTreeMap<String, Value>,
    pub schemas: BTreeMap<String, Value>,
}

/// Extensible schema registry populated by PR 1 framework types and extended by domain controllers.
#[derive(Debug, Clone)]
pub struct OpenApiSchemaRegistry {
    schemas: BTreeMap<String, Value>,
    tags: BTreeMap<String, String>,
}

impl Default for OpenApiSchemaRegistry {
    fn default() -> Self {
        let mut reg = Self {
            schemas: BTreeMap::new(),
            tags: BTreeMap::new(),
        };
        reg.register_builtin_framework_schemas();
        reg
    }
}

impl OpenApiSchemaRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_schema(&mut self, name: impl Into<String>, schema: Value) {
        self.schemas.insert(name.into(), schema);
    }

    pub fn register_tag(&mut self, name: impl Into<String>, description: impl Into<String>) {
        self.tags.insert(name.into(), description.into());
    }

    pub fn schemas(&self) -> &BTreeMap<String, Value> {
        &self.schemas
    }

    fn register_builtin_framework_schemas(&mut self) {
        self.register_tag("system", "Control Plane health, readiness, metrics, and OpenAPI introspection");
        self.register_tag("auth", "Local HMAC session issuance, bearer tokens, and CSRF lifecycle");
        self.register_tag("events", "Real-time Server-Sent Events (SSE) broadcast & replay streams");

        self.register_schema(
            "FieldViolation",
            json!({
                "type": "object",
                "required": ["field", "code", "message"],
                "properties": {
                    "field": { "type": "string" },
                    "code": { "type": "string" },
                    "message": { "type": "string" },
                    "rejected_value": {}
                }
            }),
        );

        self.register_schema(
            "ProblemDetails",
            json!({
                "type": "object",
                "required": ["type", "title", "status", "detail", "error_code", "timestamp_ms", "retryable"],
                "properties": {
                    "type": { "type": "string", "format": "uri" },
                    "title": { "type": "string" },
                    "status": { "type": "integer", "minimum": 100, "maximum": 599 },
                    "detail": { "type": "string" },
                    "instance": { "type": ["string", "null"] },
                    "error_code": { "type": "string" },
                    "request_id": { "type": ["string", "null"] },
                    "timestamp_ms": { "type": "integer" },
                    "retryable": { "type": "boolean" },
                    "retry_after_secs": { "type": ["integer", "null"] },
                    "violations": {
                        "type": "array",
                        "items": { "$ref": "#/components/schemas/FieldViolation" }
                    }
                }
            }),
        );

        self.register_schema(
            "PageMeta",
            json!({
                "type": "object",
                "required": ["limit", "offset", "returned", "has_more"],
                "properties": {
                    "limit": { "type": "integer", "minimum": 1 },
                    "offset": { "type": "integer", "minimum": 0 },
                    "returned": { "type": "integer", "minimum": 0 },
                    "total_estimate": { "type": ["integer", "null"] },
                    "has_more": { "type": "boolean" },
                    "next_cursor": { "type": ["string", "null"] }
                }
            }),
        );

        self.register_schema(
            "SseEvent",
            json!({
                "type": "object",
                "required": ["id", "topic", "event_type", "data", "timestamp_ms"],
                "properties": {
                    "id": { "type": "integer", "minimum": 0 },
                    "topic": { "type": "string" },
                    "event_type": { "type": "string" },
                    "data": { "type": "string" },
                    "retry_ms": { "type": ["integer", "null"] },
                    "timestamp_ms": { "type": "integer" }
                }
            }),
        );

        self.register_schema(
            "HealthReport",
            json!({
                "type": "object",
                "required": ["status", "version", "uptime_ms", "sse", "requests_total"],
                "properties": {
                    "status": { "type": "string", "enum": ["healthy", "degraded"] },
                    "version": { "type": "string" },
                    "uptime_ms": { "type": "integer" },
                    "requests_total": { "type": "integer" },
                    "sse": {
                        "type": "object",
                        "properties": {
                            "latest_event_id": { "type": "integer" },
                            "buffered_events": { "type": "integer" },
                            "active_subscribers": { "type": "integer" }
                        }
                    }
                }
            }),
        );

        self.register_schema(
            "SessionLoginRequest",
            json!({
                "type": "object",
                "required": ["subject"],
                "properties": {
                    "subject": { "type": "string", "minLength": 1 },
                    "role": { "type": "string", "enum": ["viewer", "operator", "admin"] },
                    "scopes": { "type": "array", "items": { "type": "string" } },
                    "ttl_secs": { "type": ["integer", "null"], "minimum": 60 }
                }
            }),
        );

        self.register_schema(
            "SessionTokenResponse",
            json!({
                "type": "object",
                "required": ["token", "csrf_token", "subject", "role", "expires_at_ms"],
                "properties": {
                    "token": { "type": "string" },
                    "csrf_token": { "type": "string" },
                    "subject": { "type": "string" },
                    "role": { "type": "string" },
                    "expires_at_ms": { "type": "integer" }
                }
            }),
        );
    }
}

/// Converts radix router templates (`/api/v1/sessions/:id` or `/studio/*asset`)
/// into OpenAPI 3.1 path templates (`/api/v1/sessions/{id}` or `/studio/{asset}`).
pub fn router_template_to_openapi_path(template: &str) -> String {
    if template.is_empty() || template == "/" {
        return "/".to_string();
    }
    let converted: Vec<String> = template
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| {
            if let Some(name) = seg.strip_prefix(':').or_else(|| seg.strip_prefix('*')) {
                let param = if name.is_empty() { "path" } else { name };
                format!("{{{param}}}")
            } else {
                seg.to_string()
            }
        })
        .collect();
    format!("/{}", converted.join("/"))
}

/// Compiles registered route descriptors and component schemas into an OpenAPI 3.1.0 document.
pub fn generate_openapi_spec(
    routes: &[&RouteDescriptor],
    registry: &OpenApiSchemaRegistry,
    server_url: &str,
) -> OpenApiDocument {
    let mut paths: BTreeMap<String, OpenApiPathItem> = BTreeMap::new();
    let mut discovered_tags = registry.tags.clone();

    for desc in routes {
        let oa_path = router_template_to_openapi_path(&desc.template);
        for t in &desc.tags {
            discovered_tags
                .entry(t.clone())
                .or_insert_with(|| format!("Endpoints tagged `{t}`"));
        }

        let op = build_operation(desc, registry);
        let item = paths.entry(oa_path).or_default();
        match desc.method {
            HttpMethod::Get => item.get = Some(op),
            HttpMethod::Post => item.post = Some(op),
            HttpMethod::Put => item.put = Some(op),
            HttpMethod::Patch => item.patch = Some(op),
            HttpMethod::Delete => item.delete = Some(op),
            HttpMethod::Options => item.options = Some(op),
            HttpMethod::Head => item.head = Some(op),
        }
    }

    let mut security_schemes = BTreeMap::new();
    security_schemes.insert(
        "BearerAuth".to_string(),
        json!({
            "type": "http",
            "scheme": "bearer",
            "bearerFormat": "HMAC-SHA256 / API-Key",
            "description": "HMAC-signed acp1.<payload>.<sig> bearer token or static CLI API key"
        }),
    );
    security_schemes.insert(
        "CookieSession".to_string(),
        json!({
            "type": "apiKey",
            "in": "cookie",
            "name": SESSION_COOKIE_NAME,
            "description": "HttpOnly SameSite=Strict Studio session cookie"
        }),
    );
    security_schemes.insert(
        "CsrfHeader".to_string(),
        json!({
            "type": "apiKey",
            "in": "header",
            "name": CSRF_HEADER_NAME,
            "description": "HMAC-bound CSRF token required on mutating cookie-authenticated requests"
        }),
    );

    let tags = discovered_tags
        .into_iter()
        .map(|(name, description)| OpenApiTag { name, description })
        .collect();

    OpenApiDocument {
        openapi: OPENAPI_VERSION_3_1.to_string(),
        json_schema_dialect: JSON_SCHEMA_DIALECT_2020_12.to_string(),
        info: OpenApiInfo {
            title: "Aumn-Agent Local Mission Control & Studio API".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            summary: "Local Web Control Plane REST, SSE streaming, and Studio Inspector API".to_string(),
            description: "Self-hosted HTTP/1.1 & Server-Sent Events control plane governing agent chat turns, background tasks, cron schedules, human-in-the-loop approvals, DAG traces, memory graphs, and configuration.".to_string(),
            license: OpenApiLicense {
                name: "MIT".to_string(),
                identifier: "MIT".to_string(),
            },
        },
        servers: vec![OpenApiServer {
            url: server_url.to_string(),
            description: "Localhost loopback Control Plane instance".to_string(),
        }],
        tags,
        paths,
        components: OpenApiComponents {
            security_schemes,
            schemas: registry.schemas.clone(),
        },
    }
}

fn build_operation(desc: &RouteDescriptor, registry: &OpenApiSchemaRegistry) -> OpenApiOperation {
    let mut parameters = Vec::with_capacity(desc.path_params.len() + desc.query_params.len() + 1);
    for p in &desc.path_params {
        parameters.push(param_doc_to_openapi(p, "path", true));
    }
    for q in &desc.query_params {
        parameters.push(param_doc_to_openapi(q, "query", q.required));
    }
    if desc.is_sse {
        parameters.push(OpenApiParameter {
            name: "Last-Event-ID".to_string(),
            location: "header".to_string(),
            required: false,
            description: "Optional monotonic event sequence ID for ring-buffer catch-up replay"
                .to_string(),
            schema: json!({ "type": "integer", "minimum": 0 }),
        });
    }

    let request_body = desc.request_body.as_ref().map(|req| {
        let mut content = BTreeMap::new();
        content.insert(
            req.content_type.clone(),
            OpenApiMediaType {
                schema: resolve_schema_ref(&req.schema_name, registry),
            },
        );
        OpenApiRequestBody {
            required: true,
            description: req.description.clone(),
            content,
        }
    });

    let mut responses = BTreeMap::new();
    let status_key = desc.success_status.code().to_string();
    let success_resp = if let Some(resp_doc) = &desc.response_body {
        let mut content = BTreeMap::new();
        let schema_val = if resp_doc.content_type == "application/json" {
            json!({
                "type": "object",
                "required": ["ok", "timestamp_ms"],
                "properties": {
                    "ok": { "type": "boolean", "const": true },
                    "data": resolve_schema_ref(&resp_doc.schema_name, registry),
                    "request_id": { "type": "string" },
                    "timestamp_ms": { "type": "integer" }
                }
            })
        } else {
            resolve_schema_ref(&resp_doc.schema_name, registry)
        };
        content.insert(
            resp_doc.content_type.clone(),
            OpenApiMediaType { schema: schema_val },
        );
        OpenApiResponse {
            description: resp_doc.description.clone(),
            content,
        }
    } else if desc.success_status.allows_body() {
        let mut content = BTreeMap::new();
        content.insert(
            "application/json".to_string(),
            OpenApiMediaType {
                schema: json!({ "type": "object" }),
            },
        );
        OpenApiResponse {
            description: desc.success_status.reason_phrase().to_string(),
            content,
        }
    } else {
        OpenApiResponse {
            description: desc.success_status.reason_phrase().to_string(),
            content: BTreeMap::new(),
        }
    };
    responses.insert(status_key, success_resp);

    // Attach standard RFC 9457 Problem Details error responses.
    for (err_code, err_desc) in [
        ("400", "Bad Request or malformed parameters"),
        ("429", "Rate limit exceeded"),
        ("500", "Internal Control Plane error"),
    ] {
        responses.insert(err_code.to_string(), problem_response(err_desc));
    }

    let mut security = Vec::new();
    if let AuthPolicy::RequireRole(role) = desc.auth_policy {
        let scopes = vec![role.as_str().to_string()];
        let mut bearer_req = BTreeMap::new();
        bearer_req.insert("BearerAuth".to_string(), scopes.clone());
        security.push(bearer_req);

        let mut cookie_req = BTreeMap::new();
        cookie_req.insert("CookieSession".to_string(), scopes);
        if desc.method.requires_csrf_protection() {
            cookie_req.insert("CsrfHeader".to_string(), Vec::new());
        }
        security.push(cookie_req);

        responses.insert(
            "401".to_string(),
            problem_response("Authentication required or token expired"),
        );
        responses.insert(
            "403".to_string(),
            problem_response("Insufficient RBAC role, CSRF mismatch, or forbidden Origin"),
        );
    }

    OpenApiOperation {
        operation_id: desc.operation_id.clone(),
        summary: desc.summary.clone(),
        description: desc.description.clone(),
        tags: desc.tags.clone(),
        parameters,
        request_body,
        responses,
        security,
        deprecated: desc.deprecated,
    }
}

fn param_doc_to_openapi(doc: &ParamDoc, location: &str, force_required: bool) -> OpenApiParameter {
    OpenApiParameter {
        name: doc.name.clone(),
        location: location.to_string(),
        required: force_required || doc.required,
        description: doc.description.clone(),
        schema: json!({ "type": doc.scalar_type.as_openapi_type() }),
    }
}

fn resolve_schema_ref(schema_name: &str, registry: &OpenApiSchemaRegistry) -> Value {
    if registry.schemas.contains_key(schema_name) {
        json!({ "$ref": format!("#/components/schemas/{schema_name}") })
    } else if matches!(schema_name, "string" | "integer" | "number" | "boolean") {
        json!({ "type": schema_name })
    } else {
        json!({
            "type": "object",
            "title": schema_name
        })
    }
}

fn problem_response(description: &str) -> OpenApiResponse {
    let mut content = BTreeMap::new();
    content.insert(
        "application/problem+json".to_string(),
        OpenApiMediaType {
            schema: json!({ "$ref": "#/components/schemas/ProblemDetails" }),
        },
    );
    OpenApiResponse {
        description: description.to_string(),
        content,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::error::HttpStatus;
    use crate::control_plane::extract::AccessRole;
    use crate::control_plane::router::{ParamScalarType, Router};

    #[test]
    fn generates_valid_openapi_3_1_document_from_router() {
        let mut router: Router<()> = Router::new();
        router
            .get(
                "/api/v1/sessions/:session_id",
                |_ctx: crate::control_plane::extract::RequestContext<()>| async {
                    crate::control_plane::http::HttpResponse::ok()
                },
            )
            .operation_id("get_session_by_id")
            .tag("sessions")
            .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
            .query_param("include_messages", ParamScalarType::Boolean, false, "Embed recent messages")
            .response_schema("HealthReport", HttpStatus::OK, "Session payload");

        router
            .get(
                "/api/v1/events",
                |_ctx: crate::control_plane::extract::RequestContext<()>| async {
                    crate::control_plane::http::HttpResponse::ok()
                },
            )
            .operation_id("stream_events")
            .tag("events")
            .sse_stream("SseEvent", "Live event stream");

        let registry = OpenApiSchemaRegistry::new();
        let descriptors = router.descriptors();
        let spec = generate_openapi_spec(&descriptors, &registry, "http://127.0.0.1:7788");

        assert_eq!(spec.openapi, "3.1.0");
        assert!(spec.paths.contains_key("/api/v1/sessions/{session_id}"));
        let get_op = spec.paths["/api/v1/sessions/{session_id}"]
            .get
            .as_ref()
            .unwrap();
        assert_eq!(get_op.operation_id, "get_session_by_id");
        assert_eq!(get_op.parameters.len(), 2);
        assert_eq!(get_op.security.len(), 2);
        assert!(get_op.responses.contains_key("401"));

        let sse_op = spec.paths["/api/v1/events"].get.as_ref().unwrap();
        assert!(
            sse_op.responses["200"]
                .content
                .contains_key("text/event-stream")
        );
    }
}
