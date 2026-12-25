//! Segment-trie HTTP router with `:param` and `*wildcard` capture, `405 Allow`
//! negotiation, composable async middleware chain, and OpenAPI route metadata.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::control_plane::error::{ControlPlaneError, HttpStatus};
use crate::control_plane::extract::{AuthPolicy, PathParams, RequestContext};
use crate::control_plane::http::{HttpMethod, HttpRequest, HttpResponse, IntoResponse};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Async endpoint handler trait erased inside the radix router.
pub trait RouteHandler<S>: Send + Sync + 'static {
    fn call<'a>(&'a self, ctx: RequestContext<S>) -> BoxFuture<'a, HttpResponse>;
}

impl<S, F, Fut, R> RouteHandler<S> for F
where
    S: Send + Sync + 'static,
    F: Fn(RequestContext<S>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
    R: IntoResponse + 'static,
{
    fn call<'a>(&'a self, ctx: RequestContext<S>) -> BoxFuture<'a, HttpResponse> {
        Box::pin(async move { (self)(ctx).await.into_response() })
    }
}

/// Composable async middleware executing around route handlers.
pub trait Middleware<S>: Send + Sync + 'static {
    fn name(&self) -> &'static str {
        "middleware"
    }

    fn handle<'a>(
        &'a self,
        ctx: RequestContext<S>,
        next: Next<'a, S>,
    ) -> BoxFuture<'a, HttpResponse>;
}

/// Continuation handle invoking the remaining middleware chain and final route handler.
pub struct Next<'a, S> {
    middlewares: &'a [Arc<dyn Middleware<S>>],
    endpoint: &'a dyn RouteHandler<S>,
}

impl<'a, S: Send + Sync + 'static> Next<'a, S> {
    pub fn run(self, ctx: RequestContext<S>) -> BoxFuture<'a, HttpResponse> {
        if let Some((first, rest)) = self.middlewares.split_first() {
            let next = Next {
                middlewares: rest,
                endpoint: self.endpoint,
            };
            first.handle(ctx, next)
        } else {
            self.endpoint.call(ctx)
        }
    }
}

/// Primitive JSON Schema type descriptor attached to route parameters and payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamScalarType {
    String,
    Integer,
    Number,
    Boolean,
}

impl ParamScalarType {
    pub const fn as_openapi_type(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
        }
    }
}

/// Documentation metadata for a single path or query parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamDoc {
    pub name: String,
    pub description: String,
    pub required: bool,
    pub scalar_type: ParamScalarType,
}

impl ParamDoc {
    pub fn required(
        name: impl Into<String>,
        scalar_type: ParamScalarType,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            required: true,
            scalar_type,
        }
    }

    pub fn optional(
        name: impl Into<String>,
        scalar_type: ParamScalarType,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            required: false,
            scalar_type,
        }
    }
}

/// Schema reference or inline structural description attached to route docs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaRefDoc {
    pub schema_name: String,
    pub content_type: String,
    pub description: String,
}

impl SchemaRefDoc {
    pub fn json(schema_name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            schema_name: schema_name.into(),
            content_type: "application/json".to_string(),
            description: description.into(),
        }
    }

    pub fn custom(
        schema_name: impl Into<String>,
        content_type: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            schema_name: schema_name.into(),
            content_type: content_type.into(),
            description: description.into(),
        }
    }
}

/// Self-describing metadata for each registered route consumed by the OpenAPI 3.1 generator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteDescriptor {
    pub method: HttpMethod,
    pub template: String,
    pub operation_id: String,
    pub summary: String,
    pub description: String,
    pub tags: Vec<String>,
    pub auth_policy: AuthPolicy,
    pub path_params: Vec<ParamDoc>,
    pub query_params: Vec<ParamDoc>,
    pub request_body: Option<SchemaRefDoc>,
    pub response_body: Option<SchemaRefDoc>,
    pub success_status: HttpStatus,
    pub is_sse: bool,
    pub deprecated: bool,
}

impl RouteDescriptor {
    pub fn new(method: HttpMethod, template: &str) -> Self {
        let auto_params = extract_template_param_docs(template);
        let default_op_id = synthesize_operation_id(method, template);
        Self {
            method,
            template: normalize_route_template(template),
            operation_id: default_op_id,
            summary: format!("{} {}", method.as_str(), template),
            description: String::new(),
            tags: Vec::new(),
            auth_policy: AuthPolicy::Public,
            path_params: auto_params,
            query_params: Vec::new(),
            request_body: None,
            response_body: None,
            success_status: HttpStatus::OK,
            is_sse: false,
            deprecated: false,
        }
    }
}

fn normalize_route_template(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn extract_template_param_docs(template: &str) -> Vec<ParamDoc> {
    let mut out = Vec::new();
    for seg in template.split('/').filter(|s| !s.is_empty()) {
        if let Some(name) = seg.strip_prefix(':').or_else(|| seg.strip_prefix('*'))
            && !name.is_empty()
        {
            out.push(ParamDoc::required(
                name,
                ParamScalarType::String,
                format!("Path parameter `{name}`"),
            ));
        }
    }
    out
}

fn synthesize_operation_id(method: HttpMethod, template: &str) -> String {
    let mut tokens = vec![method.as_str().to_ascii_lowercase()];
    for seg in template.split('/').filter(|s| !s.is_empty()) {
        let clean = seg
            .trim_start_matches(':')
            .trim_start_matches('*')
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
            .collect::<String>();
        if !clean.is_empty() {
            tokens.push(clean);
        }
    }
    tokens.join("_")
}

struct RegisteredRoute<S> {
    descriptor: RouteDescriptor,
    handler: Arc<dyn RouteHandler<S>>,
}

/// Trie node supporting static segment children, a `:param` child, and a `*wildcard` catch-all child.
struct TrieNode {
    static_children: BTreeMap<String, TrieNode>,
    param_child: Option<(String, Box<TrieNode>)>,
    wildcard_child: Option<(String, usize)>,
    methods: BTreeMap<HttpMethod, usize>,
}

impl Default for TrieNode {
    fn default() -> Self {
        Self {
            static_children: BTreeMap::new(),
            param_child: None,
            wildcard_child: None,
            methods: BTreeMap::new(),
        }
    }
}

enum SegmentKind {
    Static(String),
    Param(String),
    Wildcard(String),
}

fn parse_template_segments(template: &str) -> Vec<SegmentKind> {
    let norm = normalize_route_template(template);
    if norm == "/" {
        return Vec::new();
    }
    norm.split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| {
            if let Some(p) = seg.strip_prefix(':') {
                SegmentKind::Param(p.to_string())
            } else if let Some(w) = seg.strip_prefix('*') {
                SegmentKind::Wildcard(if w.is_empty() {
                    "path".to_string()
                } else {
                    w.to_string()
                })
            } else {
                SegmentKind::Static(seg.to_string())
            }
        })
        .collect()
}

/// Outcome of probing the segment trie for an incoming `(method, path)` pair.
pub enum RouteLookup<'a, S> {
    Matched {
        descriptor: &'a RouteDescriptor,
        handler: &'a Arc<dyn RouteHandler<S>>,
        params: PathParams,
        head_fallback: bool,
    },
    MethodMismatch {
        allowed: Vec<HttpMethod>,
    },
    NotFound,
}

/// Fluent builder for annotating a newly registered route before adding more routes.
pub struct RouteEntryMut<'a, S> {
    router: &'a mut Router<S>,
    route_idx: usize,
}

impl<'a, S> RouteEntryMut<'a, S> {
    pub fn operation_id(self, op_id: impl Into<String>) -> Self {
        self.router.routes[self.route_idx].descriptor.operation_id = op_id.into();
        self
    }

    pub fn summary(self, summary: impl Into<String>) -> Self {
        self.router.routes[self.route_idx].descriptor.summary = summary.into();
        self
    }

    pub fn description(self, description: impl Into<String>) -> Self {
        self.router.routes[self.route_idx].descriptor.description = description.into();
        self
    }

    pub fn tag(self, tag: impl Into<String>) -> Self {
        self.router.routes[self.route_idx]
            .descriptor
            .tags
            .push(tag.into());
        self
    }

    pub fn auth(self, policy: AuthPolicy) -> Self {
        self.router.routes[self.route_idx].descriptor.auth_policy = policy;
        self
    }

    pub fn query_param(
        self,
        name: impl Into<String>,
        scalar_type: ParamScalarType,
        required: bool,
        description: impl Into<String>,
    ) -> Self {
        let doc = if required {
            ParamDoc::required(name, scalar_type, description)
        } else {
            ParamDoc::optional(name, scalar_type, description)
        };
        self.router.routes[self.route_idx]
            .descriptor
            .query_params
            .push(doc);
        self
    }

    pub fn request_schema(
        self,
        schema_name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        self.router.routes[self.route_idx].descriptor.request_body =
            Some(SchemaRefDoc::json(schema_name, description));
        self
    }

    pub fn response_schema(
        self,
        schema_name: impl Into<String>,
        status: HttpStatus,
        description: impl Into<String>,
    ) -> Self {
        let desc = &mut self.router.routes[self.route_idx].descriptor;
        desc.success_status = status;
        desc.response_body = Some(SchemaRefDoc::json(schema_name, description));
        self
    }

    pub fn custom_response(
        self,
        schema_name: impl Into<String>,
        content_type: impl Into<String>,
        status: HttpStatus,
        description: impl Into<String>,
    ) -> Self {
        let desc = &mut self.router.routes[self.route_idx].descriptor;
        desc.success_status = status;
        desc.response_body = Some(SchemaRefDoc::custom(schema_name, content_type, description));
        self
    }

    pub fn sse_stream(self, event_schema: impl Into<String>, description: impl Into<String>) -> Self {
        let desc = &mut self.router.routes[self.route_idx].descriptor;
        desc.is_sse = true;
        desc.response_body = Some(SchemaRefDoc::custom(
            event_schema,
            "text/event-stream",
            description,
        ));
        self
    }
}

/// Pure-Rust compressed segment-trie HTTP router with middleware pipeline & OpenAPI introspection.
pub struct Router<S> {
    root: TrieNode,
    routes: Vec<RegisteredRoute<S>>,
    middlewares: Vec<Arc<dyn Middleware<S>>>,
}

impl<S> Default for Router<S> {
    fn default() -> Self {
        Self {
            root: TrieNode::default(),
            routes: Vec::new(),
            middlewares: Vec::new(),
        }
    }
}

impl<S: Send + Sync + 'static> Router<S> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn layer<M: Middleware<S>>(&mut self, middleware: M) -> &mut Self {
        self.middlewares.push(Arc::new(middleware));
        self
    }

    pub fn layer_arc(&mut self, middleware: Arc<dyn Middleware<S>>) -> &mut Self {
        self.middlewares.push(middleware);
        self
    }

    pub fn route<H: RouteHandler<S>>(
        &mut self,
        method: HttpMethod,
        template: &str,
        handler: H,
    ) -> RouteEntryMut<'_, S> {
        let descriptor = RouteDescriptor::new(method, template);
        self.insert_registered(RegisteredRoute {
            descriptor,
            handler: Arc::new(handler),
        })
    }

    pub fn get<H: RouteHandler<S>>(&mut self, template: &str, handler: H) -> RouteEntryMut<'_, S> {
        self.route(HttpMethod::Get, template, handler)
    }

    pub fn post<H: RouteHandler<S>>(&mut self, template: &str, handler: H) -> RouteEntryMut<'_, S> {
        self.route(HttpMethod::Post, template, handler)
    }

    pub fn put<H: RouteHandler<S>>(&mut self, template: &str, handler: H) -> RouteEntryMut<'_, S> {
        self.route(HttpMethod::Put, template, handler)
    }

    pub fn patch<H: RouteHandler<S>>(
        &mut self,
        template: &str,
        handler: H,
    ) -> RouteEntryMut<'_, S> {
        self.route(HttpMethod::Patch, template, handler)
    }

    pub fn delete<H: RouteHandler<S>>(
        &mut self,
        template: &str,
        handler: H,
    ) -> RouteEntryMut<'_, S> {
        self.route(HttpMethod::Delete, template, handler)
    }

    fn insert_registered(&mut self, reg: RegisteredRoute<S>) -> RouteEntryMut<'_, S> {
        let idx = self.routes.len();
        let segments = parse_template_segments(&reg.descriptor.template);
        let method = reg.descriptor.method;
        self.routes.push(reg);

        let mut node = &mut self.root;
        let mut wildcard_installed = false;
        for seg in segments {
            match seg {
                SegmentKind::Static(lit) => {
                    node = node.static_children.entry(lit).or_default();
                }
                SegmentKind::Param(name) => {
                    if node.param_child.is_none() {
                        node.param_child = Some((name, Box::new(TrieNode::default())));
                    }
                    let (_, child) = node.param_child.as_mut().expect("param_child initialized");
                    node = child;
                }
                SegmentKind::Wildcard(name) => {
                    node.wildcard_child = Some((name, idx));
                    wildcard_installed = true;
                    break;
                }
            }
        }
        if !wildcard_installed {
            node.methods.insert(method, idx);
        }
        RouteEntryMut {
            router: self,
            route_idx: idx,
        }
    }

    /// Merges all routes from `other` into `self`.
    pub fn merge(&mut self, other: Self) {
        for reg in other.routes {
            self.insert_registered(reg);
        }
    }

    /// Mounts all routes from `child` under `prefix` (e.g., `/api/v1`).
    pub fn nest(&mut self, prefix: &str, child: Self) {
        let clean_prefix = normalize_route_template(prefix);
        for mut reg in child.routes {
            let combined = if clean_prefix == "/" {
                reg.descriptor.template.clone()
            } else if reg.descriptor.template == "/" {
                clean_prefix.clone()
            } else {
                format!("{}{}", clean_prefix, reg.descriptor.template)
            };
            reg.descriptor.template = combined;
            self.insert_registered(reg);
        }
    }

    /// Returns all registered route descriptors in deterministic registration order.
    pub fn descriptors(&self) -> Vec<&RouteDescriptor> {
        self.routes.iter().map(|r| &r.descriptor).collect()
    }

    /// Resolves `(method, path)` against the segment trie with backtracking across static/param/wildcard branches.
    pub fn lookup(&self, method: HttpMethod, path: &str) -> RouteLookup<'_, S> {
        let norm = normalize_route_template(path);
        let segs: Vec<&str> = if norm == "/" {
            Vec::new()
        } else {
            norm.split('/').filter(|s| !s.is_empty()).collect()
        };

        let mut params = PathParams::new();
        let mut allowed = Vec::new();
        if let Some((idx, head_fallback)) =
            self.match_node(&self.root, &segs, method, &mut params, &mut allowed)
        {
            let reg = &self.routes[idx];
            return RouteLookup::Matched {
                descriptor: &reg.descriptor,
                handler: &reg.handler,
                params,
                head_fallback,
            };
        }

        if !allowed.is_empty() {
            allowed.sort();
            allowed.dedup();
            if allowed.contains(&HttpMethod::Get) && !allowed.contains(&HttpMethod::Head) {
                allowed.push(HttpMethod::Head);
            }
            if !allowed.contains(&HttpMethod::Options) {
                allowed.push(HttpMethod::Options);
            }
            return RouteLookup::MethodMismatch { allowed };
        }
        RouteLookup::NotFound
    }

    fn match_node(
        &self,
        node: &TrieNode,
        remaining: &[&str],
        method: HttpMethod,
        params: &mut PathParams,
        allowed_sink: &mut Vec<HttpMethod>,
    ) -> Option<(usize, bool)> {
        if remaining.is_empty() {
            if let Some(&idx) = node.methods.get(&method) {
                return Some((idx, false));
            }
            if method == HttpMethod::Head
                && let Some(&idx) = node.methods.get(&HttpMethod::Get)
            {
                return Some((idx, true));
            }
            if !node.methods.is_empty() {
                allowed_sink.extend(node.methods.keys().copied());
            }
            if let Some((w_name, w_idx)) = &node.wildcard_child {
                let reg = &self.routes[*w_idx];
                if reg.descriptor.method == method {
                    params.insert(w_name.clone(), String::new());
                    return Some((*w_idx, false));
                }
                if method == HttpMethod::Head && reg.descriptor.method == HttpMethod::Get {
                    params.insert(w_name.clone(), String::new());
                    return Some((*w_idx, true));
                }
                allowed_sink.push(reg.descriptor.method);
            }
            return None;
        }

        let head = remaining[0];
        let tail = &remaining[1..];

        // 1. Exact static segment match takes highest priority.
        if let Some(static_child) = node.static_children.get(head)
            && let Some(found) = self.match_node(static_child, tail, method, params, allowed_sink)
        {
            return Some(found);
        }

        // 2. Named parameter `:param` match with backtracking.
        if let Some((param_name, param_node)) = &node.param_child {
            let prev = params.get(param_name).map(str::to_string);
            params.insert(param_name.clone(), head.to_string());
            if let Some(found) = self.match_node(param_node, tail, method, params, allowed_sink) {
                return Some(found);
            }
            if let Some(old) = prev {
                params.insert(param_name.clone(), old);
            }
        }

        // 3. Catch-all `*wildcard` match captures remaining path segments.
        if let Some((w_name, w_idx)) = &node.wildcard_child {
            let reg = &self.routes[*w_idx];
            let captured = remaining.join("/");
            if reg.descriptor.method == method {
                params.insert(w_name.clone(), captured);
                return Some((*w_idx, false));
            }
            if method == HttpMethod::Head && reg.descriptor.method == HttpMethod::Get {
                params.insert(w_name.clone(), captured);
                return Some((*w_idx, true));
            }
            allowed_sink.push(reg.descriptor.method);
        }

        None
    }

    /// Dispatches an `HttpRequest` through the registered middleware pipeline and matched endpoint.
    pub async fn dispatch(&self, request: HttpRequest, state: Arc<S>) -> HttpResponse {
        let req_id = request.request_id.clone();
        let req_path = request.path.clone();
        let req_method = request.method;

        match self.lookup(req_method, &req_path) {
            RouteLookup::Matched {
                descriptor,
                handler,
                params,
                head_fallback: _,
            } => {
                let mut ctx = RequestContext::new(request, state);
                ctx.params = params;
                ctx.matched_route = descriptor.template.clone();
                ctx.route_policy = descriptor.auth_policy;

                let next = Next {
                    middlewares: &self.middlewares,
                    endpoint: handler.as_ref(),
                };
                let mut resp = next.run(ctx).await;
                if !resp.headers.contains("x-request-id") {
                    resp.headers.insert("X-Request-Id", req_id);
                }
                resp
            }
            RouteLookup::MethodMismatch { allowed } => {
                let allow_strs: Vec<&str> = allowed.iter().map(|m| m.as_str()).collect();
                if req_method == HttpMethod::Options {
                    return HttpResponse::no_content()
                        .with_header("Allow", allow_strs.join(", "))
                        .with_header("X-Request-Id", req_id);
                }
                let err = ControlPlaneError::method_not_allowed(
                    req_method.as_str(),
                    &req_path,
                    &allow_strs,
                )
                .with_request_id(&req_id)
                .with_instance(&req_path);
                let mut resp = err.into_response();
                resp.headers.insert("X-Request-Id", req_id);
                resp
            }
            RouteLookup::NotFound => {
                let err = ControlPlaneError::not_found(format!("endpoint `{req_path}`"))
                    .with_request_id(&req_id)
                    .with_instance(&req_path);
                let mut resp = err.into_response();
                resp.headers.insert("X-Request-Id", req_id);
                resp
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn radix_router_prioritizes_static_over_param_and_handles_405() {
        let mut router: Router<String> = Router::new();
        router
            .get("/api/v1/sessions/active", |_ctx: RequestContext<String>| async {
                HttpResponse::text(HttpStatus::OK, "static-active")
            })
            .operation_id("list_active_sessions");

        router
            .get("/api/v1/sessions/:session_id", |ctx: RequestContext<String>| async move {
                let id = ctx.path_param("session_id").unwrap_or("none").to_string();
                HttpResponse::text(HttpStatus::OK, format!("param-{id}"))
            })
            .operation_id("get_session");

        router.get("/studio/*asset", |ctx: RequestContext<String>| async move {
            let p = ctx.params.get("asset").unwrap_or("").to_string();
            HttpResponse::text(HttpStatus::OK, format!("asset:{p}"))
        });

        let state = Arc::new("state".to_string());

        let r1 = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Get, "/api/v1/sessions/active"),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(
            r1.body.buffered_bytes().unwrap().as_ref(),
            b"static-active"
        );

        let r2 = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Get, "/api/v1/sessions/sess_42"),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(
            r2.body.buffered_bytes().unwrap().as_ref(),
            b"param-sess_42"
        );

        let r3 = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Delete, "/api/v1/sessions/sess_42"),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(r3.status, HttpStatus::METHOD_NOT_ALLOWED);
        assert!(r3.headers.get("allow").unwrap().contains("GET"));

        let r4 = router
            .dispatch(
                HttpRequest::synthetic(HttpMethod::Get, "/studio/css/theme.css"),
                Arc::clone(&state),
            )
            .await;
        assert_eq!(
            r4.body.buffered_bytes().unwrap().as_ref(),
            b"asset:css/theme.css"
        );
    }
}
