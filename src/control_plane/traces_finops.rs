//! Studio Execution Trace Waterfall Inspector, Gantt SVG Renderer & FinOps
//! Token/Cost Attribution Analytics Controller.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Row, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::control_plane::ControlPlaneState;
use crate::control_plane::dag_svg::{SvgTheme, xml_escape};
use crate::control_plane::error::{ControlPlaneError, CpResult, HttpStatus, now_epoch_ms};
use crate::control_plane::extract::{
    AccessRole, ApiEnvelope, AuthPolicy, CreatedEnvelope, RequestContext, serve_static_asset,
};
use crate::control_plane::http::HttpResponse;
use crate::control_plane::openapi::OpenApiSchemaRegistry;
use crate::control_plane::router::{ParamScalarType, Router};
use crate::control_plane::storage::{ControlPlaneStore, SqlWhereBuilder};

/// Persisted OpenTelemetry-style execution span stored in `cp_trace_spans`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceSpanRecord {
    pub span_id: String,
    pub trace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub operation_name: String,
    pub component: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub status: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub duration_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cost_micros: u64,
    pub attributes: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IngestSpanRequest {
    #[serde(default)]
    pub span_id: Option<String>,
    pub trace_id: String,
    #[serde(default)]
    pub parent_span_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    pub operation_name: String,
    pub component: String,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cost_micros: Option<u64>,
    #[serde(default)]
    pub attributes: Option<Value>,
}

/// Hierarchical waterfall row enriched with depth, relative offset, and exclusive self-time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaterfallSpanRow {
    pub span: TraceSpanRecord,
    pub depth: usize,
    pub offset_ms: u64,
    pub width_pct: f64,
    pub offset_pct: f64,
    pub self_time_ms: u64,
}

/// Complete assembled trace waterfall with critical latency & cost summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceWaterfallReport {
    pub trace_id: String,
    pub root_operation: String,
    pub trace_start_ms: i64,
    pub trace_end_ms: i64,
    pub wall_time_ms: u64,
    pub span_count: usize,
    pub error_spans: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_cost_micros: u64,
    pub rows: Vec<WaterfallSpanRow>,
}

/// Built-in model token pricing entry (in micro-USD per 1M tokens = USD * 10^-6 / MTok -> micro-USD per 1,000 tokens).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ModelPricingRate {
    pub input_micros_per_1k: u64,
    pub output_micros_per_1k: u64,
    pub cached_micros_per_1k: u64,
}

/// Looks up token pricing rates for known frontier & local LLM identifiers.
pub fn lookup_model_pricing(model_id: &str) -> ModelPricingRate {
    let lower = model_id.to_ascii_lowercase();
    if lower.contains("opus") {
        ModelPricingRate {
            input_micros_per_1k: 15_000,
            output_micros_per_1k: 75_000,
            cached_micros_per_1k: 1_500,
        }
    } else if lower.contains("sonnet") || lower.contains("gpt-4o") || lower.contains("gemini-2.5-pro")
    {
        ModelPricingRate {
            input_micros_per_1k: 3_000,
            output_micros_per_1k: 15_000,
            cached_micros_per_1k: 300,
        }
    } else if lower.contains("haiku") || lower.contains("flash") || lower.contains("mini") {
        ModelPricingRate {
            input_micros_per_1k: 400,
            output_micros_per_1k: 2_000,
            cached_micros_per_1k: 40,
        }
    } else if lower.contains("local") || lower.contains("ollama") {
        ModelPricingRate {
            input_micros_per_1k: 0,
            output_micros_per_1k: 0,
            cached_micros_per_1k: 0,
        }
    } else {
        ModelPricingRate {
            input_micros_per_1k: 2_000,
            output_micros_per_1k: 8_000,
            cached_micros_per_1k: 200,
        }
    }
}

/// Estimates span cost in micro-USD ($0.000001) using model pricing rates when explicit cost is omitted.
pub fn estimate_span_cost_micros(
    model_id: Option<&str>,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
) -> u64 {
    let Some(model) = model_id else {
        return 0;
    };
    let rate = lookup_model_pricing(model);
    let uncached_in = input_tokens.saturating_sub(cached_tokens);
    let in_cost = (uncached_in.saturating_mul(rate.input_micros_per_1k)) / 1000;
    let cache_cost = (cached_tokens.saturating_mul(rate.cached_micros_per_1k)) / 1000;
    let out_cost = (output_tokens.saturating_mul(rate.output_micros_per_1k)) / 1000;
    in_cost.saturating_add(cache_cost).saturating_add(out_cost)
}

fn map_span_row(row: &Row<'_>) -> rusqlite::Result<TraceSpanRecord> {
    let dur: i64 = row.get(10)?;
    let in_tok: i64 = row.get(11)?;
    let out_tok: i64 = row.get(12)?;
    let cache_tok: i64 = row.get(13)?;
    let cost: i64 = row.get(14)?;
    let attr_raw: String = row.get(15)?;
    Ok(TraceSpanRecord {
        span_id: row.get(0)?,
        trace_id: row.get(1)?,
        parent_span_id: row.get(2)?,
        session_id: row.get(3)?,
        operation_name: row.get(4)?,
        component: row.get(5)?,
        model_id: row.get(6)?,
        status: row.get(7)?,
        start_ms: row.get(8)?,
        end_ms: row.get(9)?,
        duration_ms: u64::try_from(dur.max(0)).unwrap_or(0),
        input_tokens: u64::try_from(in_tok.max(0)).unwrap_or(0),
        output_tokens: u64::try_from(out_tok.max(0)).unwrap_or(0),
        cached_tokens: u64::try_from(cache_tok.max(0)).unwrap_or(0),
        cost_micros: u64::try_from(cost.max(0)).unwrap_or(0),
        attributes: serde_json::from_str(&attr_raw).unwrap_or_else(|_| json!({})),
    })
}

/// Assembles flat trace spans into a depth-first chronological waterfall report.
pub fn assemble_trace_waterfall(
    trace_id: &str,
    mut spans: Vec<TraceSpanRecord>,
) -> CpResult<TraceWaterfallReport> {
    if spans.is_empty() {
        return Err(ControlPlaneError::not_found(format!(
            "execution trace `{trace_id}`"
        )));
    }
    spans.sort_by_key(|s| (s.start_ms, std::cmp::Reverse(s.duration_ms)));

    let trace_start = spans.iter().map(|s| s.start_ms).min().unwrap_or(0);
    let trace_end = spans
        .iter()
        .map(|s| s.end_ms)
        .max()
        .unwrap_or(trace_start + 1);
    let wall_ms = u64::try_from((trace_end - trace_start).max(1)).unwrap_or(1);

    let known_ids: HashMap<String, usize> = spans
        .iter()
        .enumerate()
        .map(|(i, s)| (s.span_id.clone(), i))
        .collect();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();
    for (idx, sp) in spans.iter().enumerate() {
        if let Some(ref pid) = sp.parent_span_id
            && let Some(&p_idx) = known_ids.get(pid)
            && p_idx != idx
        {
            children.entry(p_idx).or_default().push(idx);
        } else {
            roots.push(idx);
        }
    }

    let mut ordered: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    fn dfs_flatten(
        u: usize,
        depth: usize,
        children: &HashMap<usize, Vec<usize>>,
        out: &mut Vec<(usize, usize)>,
    ) {
        out.push((u, depth));
        if let Some(kids) = children.get(&u) {
            for &k in kids {
                dfs_flatten(k, depth + 1, children, out);
            }
        }
    }
    for r in roots {
        dfs_flatten(r, 0, &children, &mut ordered);
    }

    let root_op = spans
        .first()
        .map(|s| s.operation_name.clone())
        .unwrap_or_else(|| trace_id.to_string());

    let mut total_in = 0u64;
    let mut total_out = 0u64;
    let mut total_cache = 0u64;
    let mut total_cost = 0u64;
    let mut error_spans = 0usize;
    let mut rows = Vec::with_capacity(ordered.len());

    for (idx, depth) in ordered {
        let sp = &spans[idx];
        total_in = total_in.saturating_add(sp.input_tokens);
        total_out = total_out.saturating_add(sp.output_tokens);
        total_cache = total_cache.saturating_add(sp.cached_tokens);
        total_cost = total_cost.saturating_add(sp.cost_micros);
        if matches!(sp.status.as_str(), "error" | "failed") {
            error_spans += 1;
        }

        let child_dur_sum: u64 = children
            .get(&idx)
            .map(|kids| kids.iter().map(|&k| spans[k].duration_ms).sum())
            .unwrap_or(0);
        let self_time = sp.duration_ms.saturating_sub(child_dur_sum);
        let offset_ms = u64::try_from((sp.start_ms - trace_start).max(0)).unwrap_or(0);
        let offset_pct = ((offset_ms as f64) / (wall_ms as f64) * 100.0).clamp(0.0, 99.5);
        let width_pct =
            ((sp.duration_ms.max(1) as f64) / (wall_ms as f64) * 100.0).clamp(0.5, 100.0 - offset_pct);

        rows.push(WaterfallSpanRow {
            span: sp.clone(),
            depth,
            offset_ms,
            width_pct,
            offset_pct,
            self_time_ms: self_time,
        });
    }

    Ok(TraceWaterfallReport {
        trace_id: trace_id.to_string(),
        root_operation: root_op,
        trace_start_ms: trace_start,
        trace_end_ms: trace_end,
        wall_time_ms: wall_ms,
        span_count: rows.len(),
        error_spans,
        total_input_tokens: total_in,
        total_output_tokens: total_out,
        total_cached_tokens: total_cache,
        total_cost_micros: total_cost,
        rows,
    })
}

/// Renders a `TraceWaterfallReport` into a standalone interactive Gantt waterfall `<svg>`.
pub fn render_trace_waterfall_svg(report: &TraceWaterfallReport, theme: SvgTheme) -> String {
    let (bg, row_alt, grid_line, text_main, text_muted) = match theme {
        SvgTheme::Dark => ("#0b1020", "#11182c", "#1e293b", "#f1f5f9", "#94a3b8"),
        SvgTheme::Light => ("#f8fafc", "#f1f5f9", "#cbd5e1", "#0f172a", "#475569"),
    };
    let w = 960.0_f64;
    let label_col_w = 310.0_f64;
    let timeline_w = w - label_col_w - 32.0;
    let header_h = 68.0_f64;
    let row_h = 30.0_f64;
    let h = (header_h + (report.rows.len() as f64) * row_h + 24.0).max(160.0);

    let mut svg = String::with_capacity(3072 + report.rows.len() * 420);
    svg.push_str(&format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w:.0} {h:.0}" width="{w:.0}" height="{h:.0}" role="img" aria-label="Trace Waterfall">
<style>
  .wf-title {{ font: 600 14.5px ui-sans-serif, system-ui, sans-serif; fill: {text_main}; }}
  .wf-meta {{ font: 500 11px ui-monospace, SFMono-Regular, monospace; fill: {text_muted}; }}
  .wf-op {{ font: 500 11.5px ui-monospace, SFMono-Regular, monospace; fill: {text_main}; }}
  .wf-dur {{ font: 500 10px ui-monospace, SFMono-Regular, monospace; fill: {text_muted}; }}
</style>
<rect width="100%" height="100%" rx="12" fill="{bg}" />
<text x="20" y="26" class="wf-title">Trace Waterfall • {op} ({tid})</text>
<text x="20" y="44" class="wf-meta">wall={wall}ms • spans={cnt} • errors={errs} • tokens={tok} • cost=${usd:.4}</text>
"#,
        op = xml_escape(&report.root_operation),
        tid = xml_escape(&report.trace_id),
        wall = report.wall_time_ms,
        cnt = report.span_count,
        errs = report.error_spans,
        tok = report.total_input_tokens + report.total_output_tokens,
        usd = (report.total_cost_micros as f64) / 1_000_000.0,
    ));

    for tick in 0..=4 {
        let frac = (tick as f64) * 0.25;
        let tx = label_col_w + timeline_w * frac;
        let tick_ms = ((report.wall_time_ms as f64) * frac).round() as u64;
        svg.push_str(&format!(
            "<line x1=\"{tx:.1}\" y1=\"54\" x2=\"{tx:.1}\" y2=\"{:.1}\" stroke=\"{grid_line}\" stroke-dasharray=\"2,4\" />\n",
            h - 12.0
        ));
        svg.push_str(&format!(
            "<text x=\"{tx:.1}\" y=\"62\" text-anchor=\"middle\" class=\"wf-dur\">{tick_ms}ms</text>\n"
        ));
    }

    for (idx, row) in report.rows.iter().enumerate() {
        let y = header_h + (idx as f64) * row_h;
        if idx % 2 == 1 {
            svg.push_str(&format!(
                "<rect x=\"12\" y=\"{y:.1}\" width=\"{:.1}\" height=\"{row_h:.1}\" rx=\"4\" fill=\"{row_alt}\" />\n",
                w - 24.0
            ));
        }
        let indent_x = 20.0 + (row.depth.min(8) as f64) * 14.0;
        let bar_x = label_col_w + (row.offset_pct / 100.0) * timeline_w;
        let bar_w = ((row.width_pct / 100.0) * timeline_w).max(4.0);
        let bar_col = component_bar_color(&row.span.component, &row.span.status);
        let label_txt: String = row.span.operation_name.chars().take(28).collect();

        svg.push_str(&format!(
            r#"<g class="wf-row" data-span-id="{sid}">
  <title>{tip}</title>
  <text x="{indent_x:.1}" y="{ty:.1}" class="wf-op">{lbl}</text>
  <rect x="{bar_x:.1}" y="{by:.1}" width="{bar_w:.1}" height="16" rx="4" fill="{bar_col}" />
  <text x="{dx:.1}" y="{ty:.1}" class="wf-dur">{dur}ms (self {self_t}ms)</text>
</g>
"#,
            sid = xml_escape(&row.span.span_id),
            tip = xml_escape(&format!(
                "{} [{}] start=+{}ms dur={}ms cost={}µUSD",
                row.span.operation_name,
                row.span.component,
                row.offset_ms,
                row.span.duration_ms,
                row.span.cost_micros
            )),
            ty = y + 19.0,
            lbl = xml_escape(&label_txt),
            by = y + 7.0,
            dx = (bar_x + bar_w + 6.0).min(w - 115.0),
            dur = row.span.duration_ms,
            self_t = row.self_time_ms,
        ));
    }

    svg.push_str("</svg>\n");
    svg
}

fn component_bar_color(component: &str, status: &str) -> &'static str {
    if matches!(status, "error" | "failed") {
        return "#ef4444";
    }
    match component.to_ascii_lowercase().as_str() {
        "llm" | "model" | "inference" => "#8b5cf6",
        "tool_runner" | "tool" | "mcp" => "#38bdf8",
        "memory" | "retriever" | "sqlite" => "#10b981",
        "guard" | "approval" => "#f59e0b",
        _ => "#6366f1",
    }
}

/// Computes percentile value (`0.0 ..= 1.0`) over a sorted slice of durations.
pub fn percentile_u64(sorted: &[u64], quantile: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * quantile.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Debug, Clone, Deserialize)]
pub struct BudgetCheckRequest {
    pub daily_budget_micros: u64,
    pub monthly_budget_micros: u64,
    #[serde(default)]
    pub warn_threshold_pct: Option<f64>,
}

pub fn register_traces_finops_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "studio_traces_finops",
        "Execution trace waterfall inspector, Gantt SVG renderer, and FinOps token/cost analytics",
    );
    registry.register_schema(
        "TraceWaterfallReport",
        json!({
            "type": "object",
            "required": ["trace_id", "wall_time_ms", "span_count", "total_cost_micros", "rows"],
            "properties": {
                "trace_id": { "type": "string" },
                "root_operation": { "type": "string" },
                "wall_time_ms": { "type": "integer" },
                "span_count": { "type": "integer" },
                "total_cost_micros": { "type": "integer" }
            }
        }),
    );
}

pub fn register_traces_finops_routes(router: &mut Router<ControlPlaneState>) {
    router
        .post("/api/v1/studio/traces/spans", handle_ingest_span)
        .operation_id("ingest_trace_span")
        .summary("Record an execution trace span with automatic LLM token FinOps cost attribution")
        .tag("studio_traces_finops")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .get("/api/v1/studio/traces", handle_list_traces)
        .operation_id("list_execution_traces")
        .summary("List recent aggregated execution traces with latency percentiles and cost totals")
        .tag("studio_traces_finops")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("session_id", ParamScalarType::String, false, "Filter by chat session")
        .query_param("component", ParamScalarType::String, false, "Filter by component")
        .query_param("limit", ParamScalarType::Integer, false, "Maximum traces");

    router
        .get("/api/v1/studio/traces/:trace_id", handle_get_trace_waterfall)
        .operation_id("get_trace_waterfall")
        .summary("Assemble a hierarchical trace waterfall with self-time and token breakdown")
        .tag("studio_traces_finops")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .response_schema("TraceWaterfallReport", HttpStatus::OK, "Trace waterfall report");

    router
        .get(
            "/api/v1/studio/traces/:trace_id/waterfall.svg",
            handle_render_waterfall_svg,
        )
        .operation_id("render_trace_waterfall_svg")
        .summary("Render an execution trace as a server-side Gantt waterfall SVG")
        .tag("studio_traces_finops")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .custom_response("string", "image/svg+xml", HttpStatus::OK, "Waterfall SVG");

    router
        .get("/api/v1/studio/finops/summary", handle_finops_summary)
        .operation_id("get_finops_cost_summary")
        .summary("FinOps token & micro-USD cost breakdown by model, component, cache savings, and latency")
        .tag("studio_traces_finops")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("window_hours", ParamScalarType::Integer, false, "Lookback window hours");

    router
        .get("/api/v1/studio/finops/timeseries", handle_finops_timeseries)
        .operation_id("get_finops_hourly_timeseries")
        .summary("Hourly bucketed token burn and cost time series for FinOps charts")
        .tag("studio_traces_finops")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("hours", ParamScalarType::Integer, false, "Lookback hours (1..168)");

    router
        .post("/api/v1/studio/finops/budget-check", handle_finops_budget_check)
        .operation_id("evaluate_finops_budget")
        .summary("Evaluate current 24h and 30d spend against FinOps budget thresholds and burn projection")
        .tag("studio_traces_finops")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer));
}

async fn handle_ingest_span(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<TraceSpanRecord>> {
    let req: IngestSpanRequest = ctx.json()?;
    if req.trace_id.trim().is_empty() || req.operation_name.trim().is_empty() {
        return Err(ControlPlaneError::bad_request(
            "`trace_id` and `operation_name` must be non-empty",
        ));
    }
    if req.end_ms < req.start_ms {
        return Err(ControlPlaneError::single_violation(
            "end_ms",
            "invalid_range",
            "`end_ms` cannot precede `start_ms`",
        ));
    }

    let span_id = req
        .span_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("span_{}", Uuid::new_v4().simple()));
    let duration_ms = u64::try_from((req.end_ms - req.start_ms).max(0)).unwrap_or(0);
    let cost_micros = req.cost_micros.unwrap_or_else(|| {
        estimate_span_cost_micros(
            req.model_id.as_deref(),
            req.input_tokens,
            req.output_tokens,
            req.cached_tokens,
        )
    });
    let status = req.status.unwrap_or_else(|| "ok".to_string());
    let attrs = req.attributes.unwrap_or_else(|| json!({}));
    let attrs_json = serde_json::to_string(&attrs).unwrap_or_else(|_| "{}".to_string());

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "INSERT INTO cp_trace_spans (
                span_id, trace_id, parent_span_id, session_id, operation_name,
                component, model_id, status, start_ms, end_ms, duration_ms,
                input_tokens, output_tokens, cached_tokens, cost_micros, attributes_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                span_id,
                req.trace_id.trim(),
                req.parent_span_id,
                req.session_id,
                req.operation_name.trim(),
                req.component.trim(),
                req.model_id,
                status,
                req.start_ms,
                req.end_ms,
                duration_ms as i64,
                req.input_tokens as i64,
                req.output_tokens as i64,
                req.cached_tokens as i64,
                cost_micros as i64,
                attrs_json,
            ],
        )?;
    }

    let rec = TraceSpanRecord {
        span_id,
        trace_id: req.trace_id,
        parent_span_id: req.parent_span_id,
        session_id: req.session_id,
        operation_name: req.operation_name,
        component: req.component,
        model_id: req.model_id,
        status,
        start_ms: req.start_ms,
        end_ms: req.end_ms,
        duration_ms,
        input_tokens: req.input_tokens,
        output_tokens: req.output_tokens,
        cached_tokens: req.cached_tokens,
        cost_micros,
        attributes: attrs,
    };
    ctx.state
        .sse_hub
        .publish_json("trace.span", "trace.span_ingested", &rec);
    Ok(CreatedEnvelope::new(rec, ctx.request_id(), None))
}

async fn handle_list_traces(ctx: RequestContext<ControlPlaneState>) -> CpResult<ApiEnvelope<Value>> {
    let limit = ctx
        .request
        .query
        .get_parsed::<usize>("limit")?
        .unwrap_or(40)
        .clamp(1, 200);
    let mut wb = SqlWhereBuilder::new();
    wb.push_eq_text("session_id", ctx.request.query.get("session_id"));
    wb.push_eq_text("component", ctx.request.query.get("component"));

    let sql = format!(
        "SELECT trace_id,
                MIN(operation_name) AS root_op,
                COUNT(*) AS spans,
                MIN(start_ms) AS started,
                MAX(end_ms) - MIN(start_ms) AS wall_ms,
                SUM(input_tokens + output_tokens) AS tokens,
                SUM(cost_micros) AS cost,
                SUM(CASE WHEN status IN ('error', 'failed') THEN 1 ELSE 0 END) AS errs
         FROM cp_trace_spans{}
         GROUP BY trace_id
         ORDER BY started DESC
         LIMIT {limit}",
        wb.where_sql()
    );

    let (traces, durations) = {
        let conn = ctx.state.store.lock_conn();
        let mut stmt = conn.prepare(&sql)?;
        let mut durs = Vec::new();
        let rows = stmt
            .query_map(params_from_iter(wb.params_slice().iter()), |r| {
                let wall: i64 = r.get(4)?;
                let w_u64 = u64::try_from(wall.max(0)).unwrap_or(0);
                durs.push(w_u64);
                Ok(json!({
                    "trace_id": r.get::<_, String>(0)?,
                    "root_operation": r.get::<_, String>(1)?,
                    "span_count": r.get::<_, i64>(2)?,
                    "start_ms": r.get::<_, i64>(3)?,
                    "wall_time_ms": w_u64,
                    "total_tokens": r.get::<_, i64>(5)?,
                    "total_cost_micros": r.get::<_, i64>(6)?,
                    "error_spans": r.get::<_, i64>(7)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        durs.sort_unstable();
        (rows, durs)
    };

    Ok(ApiEnvelope::new(
        json!({
            "count": traces.len(),
            "latency_p50_ms": percentile_u64(&durations, 0.50),
            "latency_p95_ms": percentile_u64(&durations, 0.95),
            "latency_p99_ms": percentile_u64(&durations, 0.99),
            "traces": traces,
        }),
        ctx.request_id(),
    ))
}

fn fetch_trace_spans(store: &ControlPlaneStore, trace_id: &str) -> CpResult<Vec<TraceSpanRecord>> {
    let conn = store.lock_conn();
    let mut stmt = conn.prepare(
        "SELECT span_id, trace_id, parent_span_id, session_id, operation_name,
                component, model_id, status, start_ms, end_ms, duration_ms,
                input_tokens, output_tokens, cached_tokens, cost_micros, attributes_json
         FROM cp_trace_spans
         WHERE trace_id = ?1
         ORDER BY start_ms ASC",
    )?;
    let spans = stmt
        .query_map([trace_id], map_span_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(spans)
}

async fn handle_get_trace_waterfall(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<TraceWaterfallReport>> {
    let trace_id = ctx.path_param("trace_id")?;
    let spans = fetch_trace_spans(&ctx.state.store, trace_id)?;
    let report = assemble_trace_waterfall(trace_id, spans)?;
    Ok(ApiEnvelope::new(report, ctx.request_id()))
}

async fn handle_render_waterfall_svg(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<HttpResponse> {
    let trace_id = ctx.path_param("trace_id")?;
    let theme = SvgTheme::parse(ctx.request.query.get("theme"));
    let spans = fetch_trace_spans(&ctx.state.store, trace_id)?;
    let report = assemble_trace_waterfall(trace_id, spans)?;
    let svg = render_trace_waterfall_svg(&report, theme);
    Ok(serve_static_asset(
        &ctx.request,
        "image/svg+xml; charset=utf-8",
        svg.into_bytes(),
        "no-cache",
    ))
}

async fn handle_finops_summary(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let hours = ctx
        .request
        .query
        .get_parsed::<i64>("window_hours")?
        .unwrap_or(168)
        .clamp(1, 2160);
    let cutoff_ms = now_epoch_ms() - hours * 3_600_000;

    let conn = ctx.state.store.lock_conn();
    let (tot_in, tot_out, tot_cache, tot_cost, span_cnt): (i64, i64, i64, i64, i64) = conn
        .query_row(
            "SELECT COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cached_tokens), 0),
                    COALESCE(SUM(cost_micros), 0),
                    COUNT(*)
             FROM cp_trace_spans
             WHERE start_ms >= ?1",
            [cutoff_ms],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;

    let mut model_stmt = conn.prepare(
        "SELECT COALESCE(model_id, 'unattributed'),
                COUNT(*),
                SUM(input_tokens),
                SUM(output_tokens),
                SUM(cached_tokens),
                SUM(cost_micros)
         FROM cp_trace_spans
         WHERE start_ms >= ?1
         GROUP BY COALESCE(model_id, 'unattributed')
         ORDER BY SUM(cost_micros) DESC",
    )?;
    let by_model = model_stmt
        .query_map([cutoff_ms], |r| {
            let m: String = r.get(0)?;
            let c: i64 = r.get(5)?;
            Ok(json!({
                "model_id": m,
                "calls": r.get::<_, i64>(1)?,
                "input_tokens": r.get::<_, i64>(2)?,
                "output_tokens": r.get::<_, i64>(3)?,
                "cached_tokens": r.get::<_, i64>(4)?,
                "cost_micros": c,
                "cost_usd": (c as f64) / 1_000_000.0,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut comp_stmt = conn.prepare(
        "SELECT component, COUNT(*), SUM(duration_ms), SUM(cost_micros)
         FROM cp_trace_spans
         WHERE start_ms >= ?1
         GROUP BY component
         ORDER BY SUM(cost_micros) DESC",
    )?;
    let by_component = comp_stmt
        .query_map([cutoff_ms], |r| {
            Ok(json!({
                "component": r.get::<_, String>(0)?,
                "spans": r.get::<_, i64>(1)?,
                "total_duration_ms": r.get::<_, i64>(2)?,
                "cost_micros": r.get::<_, i64>(3)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let cache_hit_ratio = if tot_in > 0 {
        (tot_cache as f64) / (tot_in as f64)
    } else {
        0.0
    };

    Ok(ApiEnvelope::new(
        json!({
            "window_hours": hours,
            "span_count": span_cnt,
            "total_input_tokens": tot_in,
            "total_output_tokens": tot_out,
            "total_cached_tokens": tot_cache,
            "cache_hit_ratio": cache_hit_ratio,
            "total_cost_micros": tot_cost,
            "total_cost_usd": (tot_cost as f64) / 1_000_000.0,
            "by_model": by_model,
            "by_component": by_component,
        }),
        ctx.request_id(),
    ))
}

async fn handle_finops_timeseries(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let hours = ctx
        .request
        .query
        .get_parsed::<i64>("hours")?
        .unwrap_or(24)
        .clamp(1, 168);
    let now = now_epoch_ms();
    let hour_ms = 3_600_000i64;
    let start_bucket = (now / hour_ms) - hours + 1;

    let mut buckets: BTreeMap<i64, (u64, u64)> = BTreeMap::new();
    for b in start_bucket..=(now / hour_ms) {
        buckets.insert(b, (0, 0));
    }

    {
        let conn = ctx.state.store.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT (start_ms / 3600000) AS bkt,
                    SUM(input_tokens + output_tokens),
                    SUM(cost_micros)
             FROM cp_trace_spans
             WHERE start_ms >= ?1
             GROUP BY bkt",
        )?;
        let rows = stmt.query_map([start_bucket * hour_ms], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (bkt, tok, cost) = row?;
            if let Some(slot) = buckets.get_mut(&bkt) {
                slot.0 = u64::try_from(tok.max(0)).unwrap_or(0);
                slot.1 = u64::try_from(cost.max(0)).unwrap_or(0);
            }
        }
    }

    let points: Vec<Value> = buckets
        .into_iter()
        .map(|(bkt, (tokens, cost_micros))| {
            json!({
                "bucket_start_ms": bkt * hour_ms,
                "tokens": tokens,
                "cost_micros": cost_micros,
            })
        })
        .collect();

    Ok(ApiEnvelope::new(
        json!({ "hours": hours, "points": points }),
        ctx.request_id(),
    ))
}

async fn handle_finops_budget_check(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let req: BudgetCheckRequest = ctx.json()?;
    let warn_pct = req.warn_threshold_pct.unwrap_or(80.0).clamp(1.0, 100.0);
    let now = now_epoch_ms();
    let day_ago = now - 86_400_000;
    let month_ago = now - 30 * 86_400_000;

    let (day_spend, month_spend) = {
        let conn = ctx.state.store.lock_conn();
        let d: i64 = conn.query_row(
            "SELECT COALESCE(SUM(cost_micros), 0) FROM cp_trace_spans WHERE start_ms >= ?1",
            [day_ago],
            |r| r.get(0),
        )?;
        let m: i64 = conn.query_row(
            "SELECT COALESCE(SUM(cost_micros), 0) FROM cp_trace_spans WHERE start_ms >= ?1",
            [month_ago],
            |r| r.get(0),
        )?;
        (
            u64::try_from(d.max(0)).unwrap_or(0),
            u64::try_from(m.max(0)).unwrap_or(0),
        )
    };

    let daily_pct = if req.daily_budget_micros > 0 {
        (day_spend as f64) / (req.daily_budget_micros as f64) * 100.0
    } else {
        0.0
    };
    let monthly_pct = if req.monthly_budget_micros > 0 {
        (month_spend as f64) / (req.monthly_budget_micros as f64) * 100.0
    } else {
        0.0
    };
    let projected_30d_micros = day_spend.saturating_mul(30);
    let state = if daily_pct >= 100.0 || monthly_pct >= 100.0 {
        "exceeded"
    } else if daily_pct >= warn_pct || monthly_pct >= warn_pct {
        "warning"
    } else {
        "within_budget"
    };

    Ok(ApiEnvelope::new(
        json!({
            "budget_state": state,
            "daily_spend_micros": day_spend,
            "daily_utilization_pct": daily_pct,
            "monthly_spend_micros": month_spend,
            "monthly_utilization_pct": monthly_pct,
            "projected_30d_micros": projected_30d_micros,
        }),
        ctx.request_id(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waterfall_assembler_computes_self_time_and_finops_pricing() {
        let cost = estimate_span_cost_micros(Some("claude-sonnet-4"), 10_000, 2_000, 4_000);
        // uncached 6k * 3000/1k = 18000, cached 4k * 300/1k = 1200, out 2k * 15000/1k = 30000 -> 49,200 µUSD
        assert_eq!(cost, 49_200);

        let spans = vec![
            TraceSpanRecord {
                span_id: "root".into(),
                trace_id: "tr_1".into(),
                parent_span_id: None,
                session_id: None,
                operation_name: "agent.turn".into(),
                component: "llm".into(),
                model_id: Some("claude-sonnet-4".into()),
                status: "ok".into(),
                start_ms: 1000,
                end_ms: 1500,
                duration_ms: 500,
                input_tokens: 1000,
                output_tokens: 200,
                cached_tokens: 0,
                cost_micros: 6000,
                attributes: json!({}),
            },
            TraceSpanRecord {
                span_id: "child".into(),
                trace_id: "tr_1".into(),
                parent_span_id: Some("root".into()),
                session_id: None,
                operation_name: "tool.sqlite".into(),
                component: "tool_runner".into(),
                model_id: None,
                status: "ok".into(),
                start_ms: 1100,
                end_ms: 1320,
                duration_ms: 220,
                input_tokens: 0,
                output_tokens: 0,
                cached_tokens: 0,
                cost_micros: 0,
                attributes: json!({}),
            },
        ];

        let report = assemble_trace_waterfall("tr_1", spans).unwrap();
        assert_eq!(report.wall_time_ms, 500);
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.rows[0].self_time_ms, 280);
        assert_eq!(report.rows[1].depth, 1);

        let svg = render_trace_waterfall_svg(&report, SvgTheme::Dark);
        assert!(svg.contains("agent.turn"));
        assert!(svg.contains("self 280ms"));
    }
}
