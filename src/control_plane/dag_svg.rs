//! Studio Workflow & Execution DAG Layout Engine & Interactive Server-Side SVG Renderer.
//!
//! Implements a deterministic Sugiyama-style layered graph layout in pure Rust:
//! 1. DFS 3-color cycle detection & temporary back-edge reversal for cyclic state machines
//! 2. Longest-path topological rank assignment
//! 3. Multi-pass barycenter crossing minimization across adjacent ranks
//! 4. Weighted longest-duration critical-path extraction
//! 5. Cubic-Bezier spline edge routing & zero-CDN interactive `<svg>` rendering (dark/light)

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::control_plane::ControlPlaneState;
use crate::control_plane::error::{ControlPlaneError, CpResult, HttpStatus};
use crate::control_plane::extract::{
    AccessRole, ApiEnvelope, AuthPolicy, RequestContext, serve_static_asset,
};
use crate::control_plane::http::HttpResponse;
use crate::control_plane::openapi::OpenApiSchemaRegistry;
use crate::control_plane::router::{ParamScalarType, Router};
use crate::control_plane::storage::ControlPlaneStore;

/// Visual flow direction of the rendered DAG canvas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagOrientation {
    #[default]
    LeftToRight,
    TopToBottom,
}

impl DagOrientation {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("tb" | "top_to_bottom" | "vertical") => Self::TopToBottom,
            _ => Self::LeftToRight,
        }
    }
}

/// Color theme palette applied to server-rendered SVG diagrams.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SvgTheme {
    #[default]
    Dark,
    Light,
}

impl SvgTheme {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("light") => Self::Light,
            _ => Self::Dark,
        }
    }
}

/// Input node specification submitted to the DAG layout/renderer controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagNodeInput {
    pub id: String,
    pub label: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub cost_micros: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
}

fn default_kind() -> String {
    "step".to_string()
}

fn default_status() -> String {
    "pending".to_string()
}

/// Input directed edge specification (`source -> target`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagEdgeInput {
    pub source: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub conditional: bool,
}

/// Complete DAG layout request payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DagSpec {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub orientation: DagOrientation,
    #[serde(default)]
    pub theme: SvgTheme,
    pub nodes: Vec<DagNodeInput>,
    pub edges: Vec<DagEdgeInput>,
}

/// Positioned DAG node with bounding box coordinates and critical-path membership.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionedDagNode {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub status: String,
    pub subtitle: Option<String>,
    pub duration_ms: u64,
    pub cost_micros: u64,
    pub layer: usize,
    pub order_in_layer: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub on_critical_path: bool,
}

/// Cubic Bezier spline edge (`M sx,sy C c1x,c1y c2x,c2y tx,ty`) connecting two positioned nodes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutedDagEdge {
    pub source: String,
    pub target: String,
    pub label: Option<String>,
    pub conditional: bool,
    pub back_edge: bool,
    pub on_critical_path: bool,
    pub svg_path_d: String,
    pub label_x: f64,
    pub label_y: f64,
}

/// Full geometric layout & topological analysis result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagLayoutResult {
    pub title: String,
    pub orientation: DagOrientation,
    pub canvas_width: f64,
    pub canvas_height: f64,
    pub layer_count: usize,
    pub max_parallel_width: usize,
    pub detected_back_edges: usize,
    pub critical_path_nodes: Vec<String>,
    pub critical_path_duration_ms: u64,
    pub nodes: Vec<PositionedDagNode>,
    pub edges: Vec<RoutedDagEdge>,
}

const NODE_W: f64 = 224.0;
const NODE_H: f64 = 78.0;
const H_GAP_LR: f64 = 92.0;
const V_GAP_LR: f64 = 34.0;
const H_GAP_TB: f64 = 42.0;
const V_GAP_TB: f64 = 84.0;
const CANVAS_PAD: f64 = 48.0;
const HEADER_H: f64 = 52.0;

/// Computes a deterministic Sugiyama layered layout, critical path, and Bezier edge splines.
pub fn compute_dag_layout(spec: &DagSpec) -> CpResult<DagLayoutResult> {
    if spec.nodes.len() > 500 {
        return Err(ControlPlaneError::single_violation(
            "nodes",
            "too_many_nodes",
            "DAG layout supports at most 500 nodes per diagram",
        ));
    }
    let title = spec
        .title
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Workflow Execution Graph")
        .to_string();

    if spec.nodes.is_empty() {
        return Ok(DagLayoutResult {
            title,
            orientation: spec.orientation,
            canvas_width: 480.0,
            canvas_height: 220.0,
            layer_count: 0,
            max_parallel_width: 0,
            detected_back_edges: 0,
            critical_path_nodes: Vec::new(),
            critical_path_duration_ms: 0,
            nodes: Vec::new(),
            edges: Vec::new(),
        });
    }

    let mut id_to_idx: HashMap<String, usize> = HashMap::with_capacity(spec.nodes.len());
    for (idx, n) in spec.nodes.iter().enumerate() {
        if id_to_idx.insert(n.id.clone(), idx).is_some() {
            return Err(ControlPlaneError::single_violation(
                "nodes",
                "duplicate_node_id",
                format!("duplicate DAG node id `{}`", n.id),
            ));
        }
    }

    let n_count = spec.nodes.len();
    let mut raw_adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_count];
    let mut valid_edges: Vec<(usize, usize, &DagEdgeInput)> = Vec::new();
    for edge in &spec.edges {
        if let (Some(&u), Some(&v)) = (id_to_idx.get(&edge.source), id_to_idx.get(&edge.target))
            && u != v
        {
            let e_idx = valid_edges.len();
            valid_edges.push((u, v, edge));
            raw_adj[u].push((v, e_idx));
        }
    }

    // Step 1: 3-color DFS to detect back-edges and build an acyclic working graph.
    let mut color = vec![0u8; n_count]; // 0 = white, 1 = gray, 2 = black
    let mut is_back_edge = vec![false; valid_edges.len()];
    for start in 0..n_count {
        if color[start] == 0 {
            dfs_mark_back_edges(start, &raw_adj, &mut color, &mut is_back_edge);
        }
    }

    let mut dag_out: Vec<Vec<usize>> = vec![Vec::new(); n_count];
    let mut dag_in: Vec<Vec<usize>> = vec![Vec::new(); n_count];
    let mut indegree = vec![0usize; n_count];
    for (e_idx, &(u, v, _)) in valid_edges.iter().enumerate() {
        let (from, to) = if is_back_edge[e_idx] { (v, u) } else { (u, v) };
        dag_out[from].push(to);
        dag_in[to].push(from);
        indegree[to] += 1;
    }

    // Step 2: Kahn topological sort + longest-path layer assignment & critical-path DP.
    let mut queue = VecDeque::new();
    for (idx, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            queue.push_back(idx);
        }
    }
    let mut topo_order = Vec::with_capacity(n_count);
    let mut layer = vec![0usize; n_count];
    let mut best_dist = vec![0u64; n_count];
    let mut best_prev: Vec<Option<usize>> = vec![None; n_count];

    for idx in 0..n_count {
        best_dist[idx] = spec.nodes[idx].duration_ms.max(1);
    }

    while let Some(u) = queue.pop_front() {
        topo_order.push(u);
        for &v in &dag_out[u] {
            if layer[u] + 1 > layer[v] {
                layer[v] = layer[u] + 1;
            }
            let cand_dist = best_dist[u].saturating_add(spec.nodes[v].duration_ms.max(1));
            if cand_dist > best_dist[v] {
                best_dist[v] = cand_dist;
                best_prev[v] = Some(u);
            }
            indegree[v] -= 1;
            if indegree[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    // Defensive fallback for any unvisited nodes.
    for idx in 0..n_count {
        if !topo_order.contains(&idx) {
            topo_order.push(idx);
        }
    }

    let max_layer = layer.iter().copied().max().unwrap_or(0);
    let layer_count = max_layer + 1;
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); layer_count];
    for &u in &topo_order {
        layers[layer[u]].push(u);
    }

    // Step 3: 4-sweep barycenter crossing minimization across adjacent layers.
    let mut pos_in_layer = vec![0usize; n_count];
    update_layer_positions(&layers, &mut pos_in_layer);
    for pass in 0..4 {
        if pass % 2 == 0 {
            for l in 1..layer_count {
                sort_layer_by_neighbors(&mut layers[l], &dag_in, &pos_in_layer);
                for (ord, &node_idx) in layers[l].iter().enumerate() {
                    pos_in_layer[node_idx] = ord;
                }
            }
        } else {
            for l in (0..layer_count.saturating_sub(1)).rev() {
                sort_layer_by_neighbors(&mut layers[l], &dag_out, &pos_in_layer);
                for (ord, &node_idx) in layers[l].iter().enumerate() {
                    pos_in_layer[node_idx] = ord;
                }
            }
        }
    }

    // Extract critical path by backtracking from max `best_dist` sink node.
    let mut end_idx = 0usize;
    for idx in 1..n_count {
        if best_dist[idx] > best_dist[end_idx] {
            end_idx = idx;
        }
    }
    let mut crit_set = BTreeSet::new();
    let mut crit_edges = BTreeSet::new();
    let mut crit_chain = Vec::new();
    let mut cursor_opt = Some(end_idx);
    let mut real_crit_duration = 0u64;
    while let Some(curr) = cursor_opt {
        crit_set.insert(curr);
        crit_chain.push(spec.nodes[curr].id.clone());
        real_crit_duration = real_crit_duration.saturating_add(spec.nodes[curr].duration_ms);
        if let Some(prev) = best_prev[curr] {
            crit_edges.insert((prev, curr));
        }
        cursor_opt = best_prev[curr];
    }
    crit_chain.reverse();

    // Step 4: Assign centered geometric coordinates per layer.
    let max_parallel = layers.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let (canvas_width, canvas_height, coords) =
        assign_node_coordinates(&layers, max_parallel, spec.orientation);

    let mut positioned_nodes = Vec::with_capacity(n_count);
    for (idx, n) in spec.nodes.iter().enumerate() {
        let (x, y) = coords[idx];
        positioned_nodes.push(PositionedDagNode {
            id: n.id.clone(),
            label: n.label.clone(),
            kind: n.kind.clone(),
            status: n.status.clone(),
            subtitle: n.subtitle.clone(),
            duration_ms: n.duration_ms,
            cost_micros: n.cost_micros,
            layer: layer[idx],
            order_in_layer: pos_in_layer[idx],
            x,
            y,
            width: NODE_W,
            height: NODE_H,
            on_critical_path: crit_set.contains(&idx),
        });
    }

    // Step 5: Compute cubic Bezier SVG splines for all edges.
    let mut routed_edges = Vec::with_capacity(valid_edges.len());
    for (e_idx, &(u, v, e_in)) in valid_edges.iter().enumerate() {
        let (ux, uy) = coords[u];
        let (vx, vy) = coords[v];
        let back = is_back_edge[e_idx];
        let is_crit = !back && crit_edges.contains(&(u, v));
        let (path_d, lx, ly) = route_bezier_spline(ux, uy, vx, vy, spec.orientation, back);
        routed_edges.push(RoutedDagEdge {
            source: e_in.source.clone(),
            target: e_in.target.clone(),
            label: e_in.label.clone(),
            conditional: e_in.conditional,
            back_edge: back,
            on_critical_path: is_crit,
            svg_path_d: path_d,
            label_x: lx,
            label_y: ly,
        });
    }

    let back_count = is_back_edge.iter().filter(|&&b| b).count();
    Ok(DagLayoutResult {
        title,
        orientation: spec.orientation,
        canvas_width,
        canvas_height,
        layer_count,
        max_parallel_width: max_parallel,
        detected_back_edges: back_count,
        critical_path_nodes: crit_chain,
        critical_path_duration_ms: real_crit_duration,
        nodes: positioned_nodes,
        edges: routed_edges,
    })
}

fn dfs_mark_back_edges(
    u: usize,
    adj: &[Vec<(usize, usize)>],
    color: &mut [u8],
    is_back: &mut [bool],
) {
    color[u] = 1;
    for &(v, e_idx) in &adj[u] {
        if color[v] == 1 {
            is_back[e_idx] = true;
        } else if color[v] == 0 {
            dfs_mark_back_edges(v, adj, color, is_back);
        }
    }
    color[u] = 2;
}

fn update_layer_positions(layers: &[Vec<usize>], pos_in_layer: &mut [usize]) {
    for layer_nodes in layers {
        for (ord, &u) in layer_nodes.iter().enumerate() {
            pos_in_layer[u] = ord;
        }
    }
}

fn sort_layer_by_neighbors(
    layer_nodes: &mut [usize],
    neighbors: &[Vec<usize>],
    pos_in_layer: &[usize],
) {
    let mut barycenters: BTreeMap<usize, i64> = BTreeMap::new();
    for (current_ord, &u) in layer_nodes.iter().enumerate() {
        let nbrs = &neighbors[u];
        let scaled = if nbrs.is_empty() {
            (current_ord as i64) * 1000
        } else {
            let sum: usize = nbrs.iter().map(|&n| pos_in_layer[n]).sum();
            ((sum * 1000) / nbrs.len()) as i64
        };
        barycenters.insert(u, scaled);
    }
    layer_nodes.sort_by_key(|u| (barycenters.get(u).copied().unwrap_or(0), *u));
}

fn assign_node_coordinates(
    layers: &[Vec<usize>],
    max_parallel: usize,
    orientation: DagOrientation,
) -> (f64, f64, Vec<(f64, f64)>) {
    let total_nodes: usize = layers.iter().map(Vec::len).sum();
    let mut coords = vec![(0.0, 0.0); total_nodes];
    let layer_count = layers.len();

    match orientation {
        DagOrientation::LeftToRight => {
            let span_h = (max_parallel as f64) * NODE_H
                + (max_parallel.saturating_sub(1) as f64) * V_GAP_LR;
            let width = CANVAS_PAD * 2.0
                + (layer_count as f64) * NODE_W
                + (layer_count.saturating_sub(1) as f64) * H_GAP_LR;
            let height = HEADER_H + CANVAS_PAD * 2.0 + span_h;

            for (l_idx, l_nodes) in layers.iter().enumerate() {
                let col_h = (l_nodes.len() as f64) * NODE_H
                    + (l_nodes.len().saturating_sub(1) as f64) * V_GAP_LR;
                let y_start = HEADER_H + CANVAS_PAD + (span_h - col_h) * 0.5;
                let x = CANVAS_PAD + (l_idx as f64) * (NODE_W + H_GAP_LR);
                for (ord, &u) in l_nodes.iter().enumerate() {
                    let y = y_start + (ord as f64) * (NODE_H + V_GAP_LR);
                    coords[u] = (x, y);
                }
            }
            (width.max(480.0), height.max(240.0), coords)
        }
        DagOrientation::TopToBottom => {
            let span_w = (max_parallel as f64) * NODE_W
                + (max_parallel.saturating_sub(1) as f64) * H_GAP_TB;
            let width = CANVAS_PAD * 2.0 + span_w;
            let height = HEADER_H
                + CANVAS_PAD * 2.0
                + (layer_count as f64) * NODE_H
                + (layer_count.saturating_sub(1) as f64) * V_GAP_TB;

            for (l_idx, l_nodes) in layers.iter().enumerate() {
                let row_w = (l_nodes.len() as f64) * NODE_W
                    + (l_nodes.len().saturating_sub(1) as f64) * H_GAP_TB;
                let x_start = CANVAS_PAD + (span_w - row_w) * 0.5;
                let y = HEADER_H + CANVAS_PAD + (l_idx as f64) * (NODE_H + V_GAP_TB);
                for (ord, &u) in l_nodes.iter().enumerate() {
                    let x = x_start + (ord as f64) * (NODE_W + H_GAP_TB);
                    coords[u] = (x, y);
                }
            }
            (width.max(480.0), height.max(240.0), coords)
        }
    }
}

fn route_bezier_spline(
    ux: f64,
    uy: f64,
    vx: f64,
    vy: f64,
    orientation: DagOrientation,
    back_edge: bool,
) -> (String, f64, f64) {
    match orientation {
        DagOrientation::LeftToRight => {
            if back_edge {
                let sx = ux + NODE_W * 0.5;
                let sy = uy;
                let tx = vx + NODE_W * 0.5;
                let ty = vy;
                let arc_y = sy.min(ty) - 46.0;
                let d = format!(
                    "M {sx:.1},{sy:.1} C {sx:.1},{arc_y:.1} {tx:.1},{arc_y:.1} {tx:.1},{ty:.1}"
                );
                (d, (sx + tx) * 0.5, arc_y + 10.0)
            } else {
                let sx = ux + NODE_W;
                let sy = uy + NODE_H * 0.5;
                let tx = vx;
                let ty = vy + NODE_H * 0.5;
                let dx = ((tx - sx).abs() * 0.5).max(36.0);
                let c1x = sx + dx;
                let c2x = tx - dx;
                let d = format!(
                    "M {sx:.1},{sy:.1} C {c1x:.1},{sy:.1} {c2x:.1},{ty:.1} {tx:.1},{ty:.1}"
                );
                (d, (sx + tx) * 0.5, (sy + ty) * 0.5 - 6.0)
            }
        }
        DagOrientation::TopToBottom => {
            let sx = ux + NODE_W * 0.5;
            let sy = if back_edge { uy } else { uy + NODE_H };
            let tx = vx + NODE_W * 0.5;
            let ty = if back_edge { vy + NODE_H } else { vy };
            let dy = ((ty - sy).abs() * 0.5).max(32.0);
            let c1y = if back_edge { sy - dy } else { sy + dy };
            let c2y = if back_edge { ty + dy } else { ty - dy };
            let d =
                format!("M {sx:.1},{sy:.1} C {sx:.1},{c1y:.1} {tx:.1},{c2y:.1} {tx:.1},{ty:.1}");
            (d, (sx + tx) * 0.5 + 8.0, (sy + ty) * 0.5)
        }
    }
}

/// Escapes special XML characters (`&`, `<`, `>`, `"`, `'`) for safe SVG text & attributes.
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn truncate_ellipsis(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

/// Renders a `DagLayoutResult` into a self-contained, interactive `image/svg+xml` component.
pub fn render_dag_svg(layout: &DagLayoutResult, theme: SvgTheme) -> String {
    let (bg, grid_dot, card_bg, card_border, text_main, text_muted, edge_base, crit_accent) =
        match theme {
            SvgTheme::Dark => (
                "#0b1020",
                "#1e293b",
                "#131c31",
                "#2a3958",
                "#f1f5f9",
                "#94a3b8",
                "#475569",
                "#f59e0b",
            ),
            SvgTheme::Light => (
                "#f8fafc",
                "#cbd5e1",
                "#ffffff",
                "#cbd5e1",
                "#0f172a",
                "#475569",
                "#94a3b8",
                "#d97706",
            ),
        };

    let w = layout.canvas_width;
    let h = layout.canvas_height;
    let mut svg = String::with_capacity(4096 + layout.nodes.len() * 640);

    svg.push_str(&format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w:.0} {h:.0}" width="{w:.0}" height="{h:.0}" role="img" aria-label="{title}">
<defs>
  <pattern id="dag-grid" width="20" height="20" patternUnits="userSpaceOnUse">
    <circle cx="2" cy="2" r="1" fill="{grid_dot}" />
  </pattern>
  <marker id="arrow-normal" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
    <path d="M 0 1.5 L 10 5 L 0 8.5 z" fill="{edge_base}" />
  </marker>
  <marker id="arrow-crit" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
    <path d="M 0 1.5 L 10 5 L 0 8.5 z" fill="{crit_accent}" />
  </marker>
  <style>
    .dag-title {{ font: 600 15px ui-sans-serif, system-ui, -apple-system, sans-serif; fill: {text_main}; }}
    .dag-meta {{ font: 500 11px ui-monospace, SFMono-Regular, monospace; fill: {text_muted}; }}
    .dag-node {{ cursor: pointer; transition: opacity 140ms ease; }}
    .dag-node:hover rect.card {{ stroke-width: 2.4; filter: drop-shadow(0 4px 12px rgba(56,189,248,0.22)); }}
    .node-label {{ font: 600 12.5px ui-sans-serif, system-ui, sans-serif; fill: {text_main}; }}
    .node-sub {{ font: 400 10.5px ui-monospace, SFMono-Regular, monospace; fill: {text_muted}; }}
    .badge-txt {{ font: 700 9.5px ui-monospace, SFMono-Regular, monospace; text-transform: uppercase; }}
    .edge-lbl {{ font: 500 10px ui-monospace, SFMono-Regular, monospace; fill: {text_muted}; }}
  </style>
</defs>
<rect width="100%" height="100%" fill="{bg}" rx="12" />
<rect width="100%" height="100%" fill="url(#dag-grid)" rx="12" />
"##,
        title = xml_escape(&layout.title),
    ));

    // Header bar with topological & critical-path summary telemetry.
    svg.push_str(&format!(
        r#"<text x="24" y="30" class="dag-title">{}</text>
<text x="24" y="46" class="dag-meta">nodes={} • layers={} • max_parallel={} • critical_path={}ms</text>
"#,
        xml_escape(&layout.title),
        layout.nodes.len(),
        layout.layer_count,
        layout.max_parallel_width,
        layout.critical_path_duration_ms,
    ));

    if layout.nodes.is_empty() {
        svg.push_str(&format!(
            r#"<text x="{:.1}" y="{:.1}" text-anchor="middle" class="dag-meta">No workflow nodes recorded yet</text></svg>"#,
            w * 0.5,
            h * 0.55
        ));
        return svg;
    }

    // Edges layer.
    svg.push_str("<g class=\"dag-edges\">\n");
    for edge in &layout.edges {
        let stroke = if edge.on_critical_path {
            crit_accent
        } else {
            edge_base
        };
        let width = if edge.on_critical_path { "2.4" } else { "1.6" };
        let marker = if edge.on_critical_path {
            "url(#arrow-crit)"
        } else {
            "url(#arrow-normal)"
        };
        let dash = if edge.back_edge || edge.conditional {
            " stroke-dasharray=\"5,4\""
        } else {
            ""
        };
        svg.push_str(&format!(
            "  <path d=\"{}\" fill=\"none\" stroke=\"{stroke}\" stroke-width=\"{width}\"{dash} marker-end=\"{marker}\" />\n",
            edge.svg_path_d
        ));
        if let Some(ref lbl) = edge.label
            && !lbl.is_empty()
        {
            svg.push_str(&format!(
                "  <text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" class=\"edge-lbl\">{}</text>\n",
                edge.label_x,
                edge.label_y,
                xml_escape(&truncate_ellipsis(lbl, 20))
            ));
        }
    }
    svg.push_str("</g>\n<g class=\"dag-nodes\">\n");

    // Nodes layer.
    for node in &layout.nodes {
        let (status_fill, status_fg) = status_badge_colors(&node.status);
        let stroke_col = if node.on_critical_path {
            crit_accent
        } else {
            card_border
        };
        let stroke_w = if node.on_critical_path { "2.1" } else { "1.3" };
        let sub = node
            .subtitle
            .clone()
            .unwrap_or_else(|| format!("{} • {}ms", node.kind, node.duration_ms));

        svg.push_str(&format!(
            r#"  <g class="dag-node" data-node-id="{id}" data-status="{st}" transform="translate({x:.1},{y:.1})">
    <title>{full_title}</title>
    <rect class="card" width="{nw:.1}" height="{nh:.1}" rx="10" fill="{card_bg}" stroke="{stroke_col}" stroke-width="{stroke_w}" />
    <rect x="0" y="14" width="4" height="{bar_h:.1}" rx="2" fill="{status_fg}" />
    <text x="14" y="26" class="node-label">{lbl}</text>
    <text x="14" y="45" class="node-sub">{sub_txt}</text>
    <rect x="14" y="54" width="76" height="16" rx="8" fill="{status_fill}" />
    <text x="52" y="65" text-anchor="middle" class="badge-txt" fill="{status_fg}">{st_lbl}</text>
    <text x="{dur_x:.1}" y="65" text-anchor="end" class="node-sub">{dur}ms</text>
  </g>
"#,
            id = xml_escape(&node.id),
            st = xml_escape(&node.status),
            x = node.x,
            y = node.y,
            full_title = xml_escape(&format!(
                "{} [{}] ({}ms, {} µUSD)",
                node.label, node.status, node.duration_ms, node.cost_micros
            )),
            nw = node.width,
            nh = node.height,
            bar_h = node.height - 28.0,
            lbl = xml_escape(&truncate_ellipsis(&node.label, 24)),
            sub_txt = xml_escape(&truncate_ellipsis(&sub, 28)),
            st_lbl = xml_escape(&truncate_ellipsis(&node.status, 10)),
            dur_x = node.width - 12.0,
            dur = node.duration_ms,
        ));
    }

    svg.push_str("</g>\n</svg>\n");
    svg
}

fn status_badge_colors(status: &str) -> (&'static str, &'static str) {
    match status.to_ascii_lowercase().as_str() {
        "ok" | "succeeded" | "completed" | "approved" => ("rgba(16,185,129,0.16)", "#10b981"),
        "running" | "active" | "in_progress" => ("rgba(56,189,248,0.18)", "#38bdf8"),
        "failed" | "error" | "denied" => ("rgba(239,68,68,0.18)", "#ef4444"),
        "awaiting_approval" | "warning" | "paused" => ("rgba(245,158,11,0.18)", "#f59e0b"),
        _ => ("rgba(148,163,184,0.16)", "#94a3b8"),
    }
}

/// Projects current `cp_background_tasks` dependencies into a `DagSpec`.
pub fn build_tasks_dag_spec(
    store: &ControlPlaneStore,
    orientation: DagOrientation,
    theme: SvgTheme,
) -> CpResult<DagSpec> {
    let conn = store.lock_conn();
    let mut stmt = conn.prepare(
        "SELECT task_id, title, kind, status, depends_on_task_id,
                COALESCE(finished_at_ms - started_at_ms, 0)
         FROM cp_background_tasks
         ORDER BY created_at_ms ASC LIMIT 250",
    )?;
    let rows: Vec<(String, String, String, String, Option<String>, i64)> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut nodes = Vec::with_capacity(rows.len());
    let mut edges = Vec::new();
    for (id, title, kind, status, dep_opt, dur) in rows {
        if let Some(dep) = dep_opt {
            edges.push(DagEdgeInput {
                source: dep,
                target: id.clone(),
                label: Some("depends_on".to_string()),
                conditional: false,
            });
        }
        nodes.push(DagNodeInput {
            id,
            label: title,
            kind,
            status,
            duration_ms: u64::try_from(dur.max(0)).unwrap_or(0),
            cost_micros: 0,
            subtitle: None,
        });
    }

    Ok(DagSpec {
        title: Some("Background Task Dependency Graph".to_string()),
        orientation,
        theme,
        nodes,
        edges,
    })
}

/// Projects `cp_trace_spans` for a given `trace_id` into a hierarchical execution `DagSpec`.
pub fn build_trace_dag_spec(
    store: &ControlPlaneStore,
    trace_id: &str,
    orientation: DagOrientation,
    theme: SvgTheme,
) -> CpResult<DagSpec> {
    let conn = store.lock_conn();
    let mut stmt = conn.prepare(
        "SELECT span_id, parent_span_id, operation_name, component, status,
                duration_ms, cost_micros
         FROM cp_trace_spans
         WHERE trace_id = ?1
         ORDER BY start_ms ASC LIMIT 300",
    )?;
    let rows: Vec<(String, Option<String>, String, String, String, i64, i64)> = stmt
        .query_map([trace_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut nodes = Vec::with_capacity(rows.len());
    let mut edges = Vec::new();
    for (span_id, parent_opt, op_name, comp, status, dur, cost) in rows {
        if let Some(parent) = parent_opt {
            edges.push(DagEdgeInput {
                source: parent,
                target: span_id.clone(),
                label: None,
                conditional: false,
            });
        }
        nodes.push(DagNodeInput {
            id: span_id,
            label: op_name,
            kind: comp,
            status,
            duration_ms: u64::try_from(dur.max(0)).unwrap_or(0),
            cost_micros: u64::try_from(cost.max(0)).unwrap_or(0),
            subtitle: None,
        });
    }

    Ok(DagSpec {
        title: Some(format!("Execution Trace DAG • {trace_id}")),
        orientation,
        theme,
        nodes,
        edges,
    })
}

pub fn register_dag_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "studio_dag",
        "Sugiyama layered workflow DAG layout engine and interactive server-side SVG component renderer",
    );
    registry.register_schema(
        "DagLayoutResult",
        json!({
            "type": "object",
            "required": ["title", "canvas_width", "canvas_height", "layer_count", "critical_path_nodes", "nodes", "edges"],
            "properties": {
                "title": { "type": "string" },
                "canvas_width": { "type": "number" },
                "canvas_height": { "type": "number" },
                "layer_count": { "type": "integer" },
                "critical_path_duration_ms": { "type": "integer" },
                "critical_path_nodes": { "type": "array", "items": { "type": "string" } }
            }
        }),
    );
}

pub fn register_dag_routes(router: &mut Router<ControlPlaneState>) {
    router
        .post("/api/v1/studio/dag/layout", handle_compute_dag_layout)
        .operation_id("compute_workflow_dag_layout")
        .summary("Compute Sugiyama layered coordinates, spline edges, and critical path")
        .tag("studio_dag")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .response_schema("DagLayoutResult", HttpStatus::OK, "Positioned DAG layout");

    router
        .post("/api/v1/studio/dag/render.svg", handle_render_custom_dag_svg)
        .operation_id("render_custom_dag_svg")
        .summary("Render a posted workflow DagSpec directly into an interactive SVG diagram")
        .tag("studio_dag")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .custom_response("string", "image/svg+xml", HttpStatus::OK, "Interactive SVG document");

    router
        .get("/api/v1/studio/dag/tasks.svg", handle_render_tasks_dag_svg)
        .operation_id("render_tasks_dependency_svg")
        .summary("Render live background task dependencies as an interactive SVG DAG")
        .tag("studio_dag")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("orientation", ParamScalarType::String, false, "lr or tb")
        .query_param("theme", ParamScalarType::String, false, "dark or light")
        .custom_response("string", "image/svg+xml", HttpStatus::OK, "Task dependency SVG");

    router
        .get("/api/v1/studio/dag/traces/:trace_id", handle_render_trace_dag_svg)
        .operation_id("render_trace_dag_svg")
        .summary("Render a trace span hierarchy as an interactive SVG DAG with critical path")
        .tag("studio_dag")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("orientation", ParamScalarType::String, false, "lr or tb")
        .query_param("theme", ParamScalarType::String, false, "dark or light")
        .custom_response("string", "image/svg+xml", HttpStatus::OK, "Trace execution SVG");
}

async fn handle_compute_dag_layout(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<DagLayoutResult>> {
    let spec: DagSpec = ctx.json()?;
    let layout = compute_dag_layout(&spec)?;
    Ok(ApiEnvelope::new(layout, ctx.request_id()))
}

async fn handle_render_custom_dag_svg(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<HttpResponse> {
    let spec: DagSpec = ctx.json()?;
    let layout = compute_dag_layout(&spec)?;
    let svg = render_dag_svg(&layout, spec.theme);
    Ok(serve_static_asset(
        &ctx.request,
        "image/svg+xml; charset=utf-8",
        svg.into_bytes(),
        "no-cache",
    ))
}

async fn handle_render_tasks_dag_svg(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<HttpResponse> {
    let orient = DagOrientation::parse(ctx.request.query.get("orientation"));
    let theme = SvgTheme::parse(ctx.request.query.get("theme"));
    let spec = build_tasks_dag_spec(&ctx.state.store, orient, theme)?;
    let layout = compute_dag_layout(&spec)?;
    let svg = render_dag_svg(&layout, theme);
    Ok(serve_static_asset(
        &ctx.request,
        "image/svg+xml; charset=utf-8",
        svg.into_bytes(),
        "no-cache",
    ))
}

async fn handle_render_trace_dag_svg(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<HttpResponse> {
    let raw_id = ctx.path_param("trace_id")?;
    let trace_id = raw_id.strip_suffix(".svg").unwrap_or(raw_id);
    let orient = DagOrientation::parse(ctx.request.query.get("orientation"));
    let theme = SvgTheme::parse(ctx.request.query.get("theme"));
    let spec = build_trace_dag_spec(&ctx.state.store, trace_id, orient, theme)?;
    let layout = compute_dag_layout(&spec)?;
    let svg = render_dag_svg(&layout, theme);
    Ok(serve_static_asset(
        &ctx.request,
        "image/svg+xml; charset=utf-8",
        svg.into_bytes(),
        "no-cache",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sugiyama_layout_handles_cycles_computes_critical_path_and_renders_svg() {
        let spec = DagSpec {
            title: Some("Planner & Verifier Loop".to_string()),
            orientation: DagOrientation::LeftToRight,
            theme: SvgTheme::Dark,
            nodes: vec![
                DagNodeInput {
                    id: "plan".into(),
                    label: "Plan Tasks".into(),
                    kind: "llm".into(),
                    status: "completed".into(),
                    duration_ms: 120,
                    cost_micros: 400,
                    subtitle: None,
                },
                DagNodeInput {
                    id: "fast_tool".into(),
                    label: "Read Config".into(),
                    kind: "tool".into(),
                    status: "completed".into(),
                    duration_ms: 25,
                    cost_micros: 0,
                    subtitle: None,
                },
                DagNodeInput {
                    id: "heavy_tool".into(),
                    label: "Run Test Suite".into(),
                    kind: "tool".into(),
                    status: "running".into(),
                    duration_ms: 480,
                    cost_micros: 0,
                    subtitle: None,
                },
                DagNodeInput {
                    id: "verify".into(),
                    label: "Verify Result & Retry".into(),
                    kind: "gate".into(),
                    status: "pending".into(),
                    duration_ms: 90,
                    cost_micros: 150,
                    subtitle: None,
                },
            ],
            edges: vec![
                DagEdgeInput {
                    source: "plan".into(),
                    target: "fast_tool".into(),
                    label: None,
                    conditional: false,
                },
                DagEdgeInput {
                    source: "plan".into(),
                    target: "heavy_tool".into(),
                    label: None,
                    conditional: false,
                },
                DagEdgeInput {
                    source: "fast_tool".into(),
                    target: "verify".into(),
                    label: None,
                    conditional: false,
                },
                DagEdgeInput {
                    source: "heavy_tool".into(),
                    target: "verify".into(),
                    label: None,
                    conditional: false,
                },
                // Back-edge retry cycle verify -> plan!
                DagEdgeInput {
                    source: "verify".into(),
                    target: "plan".into(),
                    label: Some("retry < 2".into()),
                    conditional: true,
                },
            ],
        };

        let res = compute_dag_layout(&spec).unwrap();
        assert_eq!(res.layer_count, 3);
        assert_eq!(res.detected_back_edges, 1);
        assert_eq!(
            res.critical_path_nodes,
            vec!["plan", "heavy_tool", "verify"]
        );
        assert_eq!(res.critical_path_duration_ms, 690);

        let svg = render_dag_svg(&res, SvgTheme::Dark);
        assert!(svg.starts_with("<svg "));
        assert!(svg.contains("Verify Result &amp; Retry"));
        assert!(svg.contains("url(#arrow-crit)"));
    }
}
