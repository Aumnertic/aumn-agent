//! Server-Side Rendered (SSR) Mission Control Web Studio Shell (`/studio`)
//! and ETag-Cached Static Asset Router.

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::control_plane::ControlPlaneState;
use crate::control_plane::dag_svg::{SvgTheme, xml_escape};
use crate::control_plane::error::{CpResult, HttpStatus};
use crate::control_plane::extract::{
    AccessRole, ApiEnvelope, AuthPolicy, RequestContext, compute_etag, serve_static_asset,
};
use crate::control_plane::http::HttpResponse;
use crate::control_plane::openapi::OpenApiSchemaRegistry;
use crate::control_plane::router::{ParamScalarType, Router};
use crate::control_plane::security::CSRF_COOKIE_NAME;
use crate::control_plane::storage::MissionControlOverview;
use crate::control_plane::studio_assets::{
    STUDIO_APP_JS, STUDIO_FAVICON_SVG, STUDIO_MANIFEST_JSON, STUDIO_STYLES_CSS,
};

pub const THEME_COOKIE_NAME: &str = "aumn_studio_theme";

/// Initial server-hydrated view-model embedded into `/studio` and exposed on `/api/v1/studio/bootstrap`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioBootstrapViewModel {
    pub instance_name: String,
    pub version: String,
    pub theme: SvgTheme,
    pub uptime_ms: i64,
    pub overview: MissionControlOverview,
    pub asset_etags: StudioAssetDigests,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioAssetDigests {
    pub css_etag: String,
    pub js_etag: String,
    pub icon_etag: String,
}

impl StudioAssetDigests {
    pub fn current() -> Self {
        Self {
            css_etag: compute_etag(STUDIO_STYLES_CSS.as_bytes()),
            js_etag: compute_etag(STUDIO_APP_JS.as_bytes()),
            icon_etag: compute_etag(STUDIO_FAVICON_SVG.as_bytes()),
        }
    }
}

/// Resolves preferred Studio theme (`dark` or `light`) from `?theme=` query or `aumn_studio_theme` cookie.
pub fn negotiate_studio_theme(ctx: &RequestContext<ControlPlaneState>) -> SvgTheme {
    if let Some(q_theme) = ctx.request.query.get("theme") {
        return SvgTheme::parse(Some(q_theme));
    }
    if let Some(c_theme) = ctx.request.cookies.get(THEME_COOKIE_NAME) {
        return SvgTheme::parse(Some(c_theme));
    }
    SvgTheme::Dark
}

/// Renders the complete zero-CDN Mission Control Web Studio HTML5 application shell.
pub fn render_studio_shell_html(
    vm: &StudioBootstrapViewModel,
    csrf_token: Option<&str>,
) -> String {
    let theme_str = match vm.theme {
        SvgTheme::Dark => "dark",
        SvgTheme::Light => "light",
    };
    let cost_usd = (vm.overview.total_cost_micros as f64) / 1_000_000.0;
    let active_tasks = vm.overview.queued_tasks + vm.overview.running_tasks;
    let csrf_val = xml_escape(csrf_token.unwrap_or(""));

    format!(
        r##"<!DOCTYPE html>
<html lang="en" data-theme="{theme_str}">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <meta name="csrf-token" content="{csrf_val}" />
  <title>{inst} — Mission Control Studio</title>
  <link rel="icon" type="image/svg+xml" href="/studio/favicon.svg" />
  <link rel="manifest" href="/studio/manifest.json" />
  <link rel="stylesheet" href="/studio/app.css" />
</head>
<body>
  <div class="studio-shell">
    <header class="studio-topbar">
      <div class="brand-cluster">
        <img src="/studio/favicon.svg" alt="Aumn Studio" />
        <span>{inst}</span>
        <span class="badge">v{ver}</span>
      </div>
      <div style="display:flex;align-items:center;gap:12px;">
        <div class="sse-pill">
          <span id="sse-status-dot" class="sse-dot"></span>
          <span id="sse-status-label">CONNECTING</span>
          <span id="sse-seq-id">#0</span>
        </div>
        <button id="toggle-theme-btn" class="btn" type="button">Theme ({theme_str})</button>
      </div>
    </header>

    <nav class="studio-nav" aria-label="Mission Control Sections">
      <button class="nav-btn active" data-tab="chat" type="button">
        <span>Live Chat &amp; Turns</span>
        <span class="badge">{sess_cnt}</span>
      </button>
      <button class="nav-btn" data-tab="approvals" type="button">
        <span>Approval Inbox</span>
        <span id="nav-badge-approvals" class="badge alert">{appr_cnt}</span>
      </button>
      <button class="nav-btn" data-tab="tasks" type="button">
        <span>Tasks &amp; Schedules</span>
        <span class="badge">{task_cnt}</span>
      </button>
      <button class="nav-btn" data-tab="dag" type="button">
        <span>Workflow DAG &amp; Traces</span>
        <span class="badge">SVG</span>
      </button>
      <button class="nav-btn" data-tab="memory" type="button">
        <span>Memory Graph</span>
        <span class="badge">{mem_cnt}</span>
      </button>
      <button class="nav-btn" data-tab="config" type="button">
        <span>TOML &amp; Skill Editor</span>
        <span class="badge">Diff</span>
      </button>
    </nav>

    <main class="studio-main">
      <section class="kpi-grid" aria-label="Mission Control Telemetry">
        <div class="kpi-card">
          <div class="kpi-label">Active Sessions</div>
          <div id="kpi-sessions" class="kpi-val">{sess_cnt}</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Queued / Running Tasks</div>
          <div id="kpi-tasks" class="kpi-val">{task_cnt}</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Pending Approvals</div>
          <div id="kpi-approvals" class="kpi-val">{appr_cnt}</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">Active Schedules</div>
          <div id="kpi-schedules" class="kpi-val">{sched_cnt}</div>
        </div>
        <div class="kpi-card">
          <div class="kpi-label">FinOps Spend</div>
          <div id="kpi-cost" class="kpi-val">${cost_usd:.4}</div>
        </div>
      </section>

      <section class="pane-card" data-pane="chat">
        <div class="pane-header">
          <strong>Live Agent Session &amp; Tool Stream</strong>
          <select id="chat-session-select" style="max-width:290px;" aria-label="Active Session"></select>
        </div>
        <div id="chat-transcript" class="chat-transcript"></div>
        <div style="display:flex;gap:8px;margin-top:12px;">
          <input id="chat-prompt-input" type="text" placeholder="Dispatch prompt or inspect live tool turns…" />
          <button id="chat-send-btn" class="btn primary" type="button">Send Turn</button>
        </div>
      </section>

      <section class="pane-card hidden" data-pane="approvals">
        <div class="pane-header">
          <strong>Human-in-the-Loop Tool Gate Queue</strong>
          <span class="badge">RBAC Enforced</span>
        </div>
        <div id="approvals-list" class="chat-transcript"></div>
      </section>

      <section class="pane-card hidden" data-pane="tasks">
        <div class="pane-header">
          <strong>Background Workers &amp; DST-Aware Cron Dry-Run</strong>
        </div>
        <div id="tasks-list" class="chat-transcript" style="margin-bottom:16px;"></div>
        <div style="display:grid;grid-template-columns:1fr 180px auto;gap:8px;align-items:center;">
          <input id="cron-expr-input" type="text" value="*/15 9-17 * * 1-5" placeholder="5-field cron" />
          <input id="cron-tz-input" type="text" value="America/New_York" placeholder="IANA Timezone" />
          <button id="cron-preview-btn" class="btn primary" type="button">Dry-Run</button>
        </div>
        <pre id="cron-preview-output" style="margin-top:10px;font-size:12px;color:var(--fg-secondary);"></pre>
      </section>

      <section class="pane-card hidden" data-pane="dag">
        <div class="pane-header">
          <strong>Sugiyama Layered Workflow &amp; Critical-Path DAG</strong>
          <span class="badge">Server-Side SVG</span>
        </div>
        <div id="dag-svg-slot" class="svg-viewport"></div>
      </section>

      <section class="pane-card hidden" data-pane="memory">
        <div class="pane-header">
          <strong>Memory &amp; Knowledge-Graph Explorer</strong>
        </div>
        <div style="display:flex;gap:8px;margin-bottom:12px;">
          <input id="memory-query-input" type="text" placeholder="Hybrid BM25 + PageRank authority search…" />
          <button id="memory-search-btn" class="btn primary" type="button">Search</button>
        </div>
        <div id="memory-svg-slot" class="svg-viewport" style="margin-bottom:12px;"></div>
        <div id="memory-search-results" class="chat-transcript"></div>
      </section>

      <section class="pane-card hidden" data-pane="config">
        <div class="pane-header">
          <strong>Live AgentConfig TOML Editor (Secrets Redacted)</strong>
          <button id="toml-diff-btn" class="btn primary" type="button">Preview Unified Diff</button>
        </div>
        <textarea id="toml-editor-textarea" class="code-editor" spellcheck="false"></textarea>
        <div id="toml-diff-preview" style="margin-top:12px;"></div>
      </section>
    </main>

    <aside class="studio-inspector" aria-label="Real-Time SSE Event Stream">
      <strong>Real-Time SSE Feed</strong>
      <div id="sse-live-feed" class="chat-transcript"></div>
    </aside>
  </div>
  <script src="/studio/app.js"></script>
</body>
</html>
"##,
        inst = xml_escape(&vm.instance_name),
        ver = xml_escape(&vm.version),
        sess_cnt = vm.overview.active_sessions,
        appr_cnt = vm.overview.pending_approvals,
        task_cnt = active_tasks,
        sched_cnt = vm.overview.enabled_schedules,
        mem_cnt = vm.overview.memory_nodes_total,
    )
}

pub fn register_studio_ui_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "studio_ui",
        "Zero-CDN Embedded Mission Control Web Studio SSR shell and ETag-cached static assets",
    );
    registry.register_schema(
        "StudioBootstrapViewModel",
        json!({
            "type": "object",
            "required": ["instance_name", "version", "theme", "uptime_ms", "overview"],
            "properties": {
                "instance_name": { "type": "string" },
                "version": { "type": "string" },
                "theme": { "type": "string", "enum": ["dark", "light"] },
                "uptime_ms": { "type": "integer" }
            }
        }),
    );
}

pub fn register_studio_ui_routes(router: &mut Router<ControlPlaneState>) {
    router
        .get("/", handle_root_redirect)
        .operation_id("redirect_root_to_studio")
        .summary("Redirect root path `/` to `/studio`")
        .tag("studio_ui")
        .auth(AuthPolicy::Public);

    router
        .get("/studio", handle_studio_shell)
        .operation_id("serve_studio_html_shell")
        .summary("Serve the SSR-hydrated zero-CDN Mission Control Web Studio UI")
        .tag("studio_ui")
        .auth(AuthPolicy::Public)
        .query_param("theme", ParamScalarType::String, false, "dark or light")
        .custom_response("string", "text/html", HttpStatus::OK, "Mission Control Studio HTML");

    router
        .get("/studio/app.css", handle_studio_css)
        .operation_id("serve_studio_stylesheet")
        .summary("Serve embedded dark/light Studio stylesheet with ETag caching")
        .tag("studio_ui")
        .auth(AuthPolicy::Public)
        .custom_response("string", "text/css", HttpStatus::OK, "Studio CSS bundle");

    router
        .get("/studio/app.js", handle_studio_js)
        .operation_id("serve_studio_javascript")
        .summary("Serve embedded zero-CDN Studio JavaScript runtime with ETag caching")
        .tag("studio_ui")
        .auth(AuthPolicy::Public)
        .custom_response("string", "application/javascript", HttpStatus::OK, "Studio JS bundle");

    router
        .get("/studio/favicon.svg", handle_studio_favicon)
        .operation_id("serve_studio_favicon")
        .summary("Serve Studio vector icon")
        .tag("studio_ui")
        .auth(AuthPolicy::Public)
        .custom_response("string", "image/svg+xml", HttpStatus::OK, "Studio SVG icon");

    router
        .get("/studio/manifest.json", handle_studio_manifest)
        .operation_id("serve_studio_pwa_manifest")
        .summary("Serve Studio web app manifest")
        .tag("studio_ui")
        .auth(AuthPolicy::Public);

    router
        .get("/api/v1/studio/bootstrap", handle_studio_bootstrap)
        .operation_id("get_studio_bootstrap_viewmodel")
        .summary("Fetch initial Studio bootstrap KPIs, theme state, and asset digests")
        .tag("studio_ui")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .response_schema("StudioBootstrapViewModel", HttpStatus::OK, "Studio bootstrap payload");
}

async fn handle_root_redirect(_ctx: RequestContext<ControlPlaneState>) -> HttpResponse {
    HttpResponse::redirect(HttpStatus::FOUND, "/studio")
}

fn build_bootstrap_vm(ctx: &RequestContext<ControlPlaneState>) -> CpResult<StudioBootstrapViewModel> {
    let overview = ctx.state.store.overview_snapshot()?;
    Ok(StudioBootstrapViewModel {
        instance_name: ctx.state.config.instance_name.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        theme: negotiate_studio_theme(ctx),
        uptime_ms: ctx.state.uptime_ms(),
        overview,
        asset_etags: StudioAssetDigests::current(),
    })
}

async fn handle_studio_shell(ctx: RequestContext<ControlPlaneState>) -> CpResult<HttpResponse> {
    let vm = build_bootstrap_vm(&ctx)?;
    let csrf = ctx.request.cookies.get(CSRF_COOKIE_NAME);
    let html = render_studio_shell_html(&vm, csrf);
    Ok(HttpResponse::html(HttpStatus::OK, html).with_header("Cache-Control", "no-cache"))
}

async fn handle_studio_css(ctx: RequestContext<ControlPlaneState>) -> HttpResponse {
    serve_static_asset(
        &ctx.request,
        "text/css; charset=utf-8",
        STUDIO_STYLES_CSS.as_bytes(),
        "public, max-age=300",
    )
}

async fn handle_studio_js(ctx: RequestContext<ControlPlaneState>) -> HttpResponse {
    serve_static_asset(
        &ctx.request,
        "application/javascript; charset=utf-8",
        STUDIO_APP_JS.as_bytes(),
        "public, max-age=300",
    )
}

async fn handle_studio_favicon(ctx: RequestContext<ControlPlaneState>) -> HttpResponse {
    serve_static_asset(
        &ctx.request,
        "image/svg+xml; charset=utf-8",
        STUDIO_FAVICON_SVG.as_bytes(),
        "public, max-age=3600",
    )
}

async fn handle_studio_manifest(ctx: RequestContext<ControlPlaneState>) -> HttpResponse {
    serve_static_asset(
        &ctx.request,
        "application/manifest+json; charset=utf-8",
        STUDIO_MANIFEST_JSON.as_bytes(),
        "public, max-age=3600",
    )
}

async fn handle_studio_bootstrap(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<StudioBootstrapViewModel>> {
    let vm = build_bootstrap_vm(&ctx)?;
    Ok(ApiEnvelope::new(vm, ctx.request_id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_html_shell_embeds_zero_external_cdn_links_and_hydrates_kpis() {
        let vm = StudioBootstrapViewModel {
            instance_name: "Aumn Local Node".to_string(),
            version: "0.4.1".to_string(),
            theme: SvgTheme::Light,
            uptime_ms: 12_000,
            overview: MissionControlOverview {
                active_sessions: 3,
                pending_approvals: 2,
                total_cost_micros: 42_500,
                ..MissionControlOverview::default()
            },
            asset_etags: StudioAssetDigests::current(),
        };
        let html = render_studio_shell_html(&vm, Some("csrf_tok_abc"));
        assert!(html.contains("data-theme=\"light\""));
        assert!(html.contains("csrf_tok_abc"));
        assert!(html.contains("$0.0425"));
        // Strict zero-CDN verification: no https:// or http:// asset URLs anywhere!
        assert!(!html.contains("https://"));
        assert!(!html.contains("http://"));
        assert!(!STUDIO_STYLES_CSS.contains("https://"));
        assert!(!STUDIO_APP_JS.contains("https://"));
    }
}
