//! Studio Memory & Knowledge-Graph Explorer API and Concentric Ego-Graph SVG Renderer.
//!
//! Provides SQLite-backed knowledge node & relation edge management, hybrid
//! BM25/importance/recency ranked search, k-hop BFS ego-graph extraction,
//! iterative PageRank authority scoring, shortest-path entity linking, and
//! zero-CDN interactive SVG neighborhood rendering.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use rusqlite::{Row, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::control_plane::ControlPlaneState;
use crate::control_plane::dag_svg::{SvgTheme, xml_escape};
use crate::control_plane::error::{ControlPlaneError, CpResult, HttpStatus, now_epoch_ms};
use crate::control_plane::extract::{
    AccessRole, ApiEnvelope, AuthPolicy, CreatedEnvelope, CursorToken, PageMeta,
    PaginatedEnvelope, RequestContext, serve_static_asset,
};
use crate::control_plane::http::HttpResponse;
use crate::control_plane::openapi::OpenApiSchemaRegistry;
use crate::control_plane::router::{ParamScalarType, Router};
use crate::control_plane::storage::{
    ControlPlaneStore, SqlWhereBuilder, encode_json_string_vec, parse_json_string_vec,
};

/// Knowledge-graph entity or episodic memory node stored in `cp_memory_nodes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryNodeRecord {
    pub node_id: String,
    pub namespace: String,
    pub kind: String,
    pub label: String,
    pub summary: String,
    pub content: String,
    pub importance: f64,
    pub access_count: u64,
    pub tags: Vec<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Directed semantic relation connecting two memory nodes in `cp_memory_edges`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEdgeRecord {
    pub edge_id: String,
    pub source_id: String,
    pub target_id: String,
    pub relation: String,
    pub weight: f64,
    pub evidence: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpsertMemoryNodeRequest {
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
    pub kind: String,
    pub label: String,
    #[serde(default)]
    pub summary: Option<String>,
    pub content: String,
    #[serde(default)]
    pub importance: Option<f64>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateMemoryEdgeRequest {
    pub source_id: String,
    pub target_id: String,
    pub relation: String,
    #[serde(default)]
    pub weight: Option<f64>,
    #[serde(default)]
    pub evidence: Option<String>,
}

/// Ranked memory search hit combining lexical TF-IDF/BM25, importance, and recency decay.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedMemoryHit {
    pub node: MemoryNodeRecord,
    pub score: f64,
    pub lexical_score: f64,
    pub importance_boost: f64,
    pub recency_boost: f64,
    pub matched_terms: Vec<String>,
}

/// Enriched graph node inside a k-hop neighborhood subgraph with centrality telemetry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphSubgraphNode {
    pub node: MemoryNodeRecord,
    pub hop_distance: usize,
    pub degree: usize,
    pub authority_score: f64,
}

/// Extracted k-hop knowledge subgraph with PageRank authority and cluster density metrics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeSubgraph {
    pub namespace: String,
    pub focus_node_id: Option<String>,
    pub max_hops: usize,
    pub node_count: usize,
    pub edge_count: usize,
    pub connected_components: usize,
    pub density: f64,
    pub nodes: Vec<GraphSubgraphNode>,
    pub edges: Vec<MemoryEdgeRecord>,
}

fn map_node_row(row: &Row<'_>) -> rusqlite::Result<MemoryNodeRecord> {
    let acc: i64 = row.get(7)?;
    let tags_raw: String = row.get(8)?;
    Ok(MemoryNodeRecord {
        node_id: row.get(0)?,
        namespace: row.get(1)?,
        kind: row.get(2)?,
        label: row.get(3)?,
        summary: row.get(4)?,
        content: row.get(5)?,
        importance: row.get::<_, f64>(6)?.clamp(0.0, 1.0),
        access_count: u64::try_from(acc.max(0)).unwrap_or(0),
        tags: parse_json_string_vec(&tags_raw),
        created_at_ms: row.get(9)?,
        updated_at_ms: row.get(10)?,
    })
}

fn map_edge_row(row: &Row<'_>) -> rusqlite::Result<MemoryEdgeRecord> {
    Ok(MemoryEdgeRecord {
        edge_id: row.get(0)?,
        source_id: row.get(1)?,
        target_id: row.get(2)?,
        relation: row.get(3)?,
        weight: row.get::<_, f64>(4)?.max(0.01),
        evidence: row.get(5)?,
        created_at_ms: row.get(6)?,
    })
}

/// Hybrid memory search scoring candidate nodes by lexical match, importance, and exponential recency.
pub fn rank_memory_candidates(
    candidates: Vec<MemoryNodeRecord>,
    query: &str,
    now_ms: i64,
    limit: usize,
) -> Vec<RankedMemoryHit> {
    let query_terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut hits = Vec::with_capacity(candidates.len());
    for node in candidates {
        let label_low = node.label.to_ascii_lowercase();
        let summary_low = node.summary.to_ascii_lowercase();
        let content_low = node.content.to_ascii_lowercase();
        let tags_low: Vec<String> = node.tags.iter().map(|t| t.to_ascii_lowercase()).collect();

        let mut lexical = 0.0;
        let mut matched = Vec::new();
        if query_terms.is_empty() {
            lexical = 1.0;
        } else {
            for term in &query_terms {
                let mut term_pts = 0.0;
                if label_low == *term {
                    term_pts += 4.5;
                } else if label_low.contains(term) {
                    term_pts += 2.8;
                }
                if tags_low.iter().any(|t| t.contains(term)) {
                    term_pts += 2.2;
                }
                if summary_low.contains(term) {
                    term_pts += 1.5;
                }
                let content_hits = content_low.matches(term.as_str()).count();
                if content_hits > 0 {
                    // Sublinear BM25-style saturation k1 = 1.5
                    let tf = content_hits as f64;
                    term_pts += (tf * 2.5) / (tf + 1.5);
                }
                if term_pts > 0.0 {
                    lexical += term_pts;
                    matched.push(term.clone());
                }
            }
        }

        if !query_terms.is_empty() && matched.is_empty() {
            continue;
        }

        let age_days = ((now_ms - node.updated_at_ms).max(0) as f64) / 86_400_000.0;
        let recency_boost = (-age_days / 30.0).exp(); // 30-day half-decay scale
        let importance_boost = 0.5 + node.importance;
        let access_boost = 1.0 + ((node.access_count as f64) + 1.0).ln() * 0.08;
        let score = (lexical * importance_boost * access_boost) + recency_boost * 0.75;

        hits.push(RankedMemoryHit {
            node,
            score,
            lexical_score: lexical,
            importance_boost,
            recency_boost,
            matched_terms: matched,
        });
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit.clamp(1, 200));
    hits
}

/// Extracts a k-hop ego-graph (or top-importance namespace overview) and computes PageRank authority.
pub fn extract_knowledge_subgraph(
    store: &ControlPlaneStore,
    namespace: Option<&str>,
    focus_node_id: Option<&str>,
    max_hops: usize,
    max_nodes: usize,
) -> CpResult<KnowledgeSubgraph> {
    let ns = namespace.unwrap_or("default");
    let hops = max_hops.clamp(1, 4);
    let node_cap = max_nodes.clamp(4, 200);

    let (all_nodes, all_edges) = {
        let conn = store.lock_conn();
        let mut n_stmt = conn.prepare(
            "SELECT node_id, namespace, kind, label, summary, content,
                    importance, access_count, tags_json, created_at_ms, updated_at_ms
             FROM cp_memory_nodes
             WHERE namespace = ?1
             ORDER BY importance DESC, updated_at_ms DESC
             LIMIT 600",
        )?;
        let nodes_vec = n_stmt
            .query_map([ns], map_node_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut e_stmt = conn.prepare(
            "SELECT e.edge_id, e.source_id, e.target_id, e.relation, e.weight, e.evidence, e.created_at_ms
             FROM cp_memory_edges e
             JOIN cp_memory_nodes s ON s.node_id = e.source_id
             WHERE s.namespace = ?1
             LIMIT 2000",
        )?;
        let edges_vec = e_stmt
            .query_map([ns], map_edge_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        (nodes_vec, edges_vec)
    };

    let node_map: HashMap<String, MemoryNodeRecord> = all_nodes
        .into_iter()
        .map(|n| (n.node_id.clone(), n))
        .collect();

    let mut undirected_adj: HashMap<String, Vec<String>> = HashMap::new();
    for e in &all_edges {
        if node_map.contains_key(&e.source_id) && node_map.contains_key(&e.target_id) {
            undirected_adj
                .entry(e.source_id.clone())
                .or_default()
                .push(e.target_id.clone());
            undirected_adj
                .entry(e.target_id.clone())
                .or_default()
                .push(e.source_id.clone());
        }
    }

    let mut dist_map: BTreeMap<String, usize> = BTreeMap::new();
    if let Some(focus) = focus_node_id.filter(|s| !s.is_empty()) {
        if !node_map.contains_key(focus) {
            return Err(ControlPlaneError::not_found(format!(
                "memory node `{focus}` in namespace `{ns}`"
            )));
        }
        let mut q = VecDeque::new();
        dist_map.insert(focus.to_string(), 0);
        q.push_back(focus.to_string());
        while let Some(curr) = q.pop_front() {
            let d = dist_map[&curr];
            if d >= hops || dist_map.len() >= node_cap {
                continue;
            }
            if let Some(nbrs) = undirected_adj.get(&curr) {
                for nxt in nbrs {
                    if dist_map.len() >= node_cap {
                        break;
                    }
                    if !dist_map.contains_key(nxt) {
                        dist_map.insert(nxt.clone(), d + 1);
                        q.push_back(nxt.clone());
                    }
                }
            }
        }
    } else {
        let mut sorted_ids: Vec<&MemoryNodeRecord> = node_map.values().collect();
        sorted_ids.sort_by(|a, b| {
            b.importance
                .partial_cmp(&a.importance)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for n in sorted_ids.into_iter().take(node_cap) {
            dist_map.insert(n.node_id.clone(), 0);
        }
    }

    let sub_edges: Vec<MemoryEdgeRecord> = all_edges
        .into_iter()
        .filter(|e| dist_map.contains_key(&e.source_id) && dist_map.contains_key(&e.target_id))
        .collect();

    let authority = compute_pagerank_scores(&dist_map, &sub_edges);
    let components = count_connected_components(&dist_map, &sub_edges);

    let mut degree_counts: HashMap<String, usize> = HashMap::new();
    for e in &sub_edges {
        *degree_counts.entry(e.source_id.clone()).or_insert(0) += 1;
        *degree_counts.entry(e.target_id.clone()).or_insert(0) += 1;
    }

    let mut sub_nodes: Vec<GraphSubgraphNode> = dist_map
        .iter()
        .filter_map(|(id, &hop)| {
            let rec = node_map.get(id)?.clone();
            Some(GraphSubgraphNode {
                node: rec,
                hop_distance: hop,
                degree: degree_counts.get(id).copied().unwrap_or(0),
                authority_score: authority.get(id).copied().unwrap_or(0.0),
            })
        })
        .collect();
    sub_nodes.sort_by(|a, b| {
        a.hop_distance.cmp(&b.hop_distance).then_with(|| {
            b.authority_score
                .partial_cmp(&a.authority_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });

    let n = sub_nodes.len();
    let m = sub_edges.len();
    let density = if n > 1 {
        (m as f64) / ((n * (n - 1)) as f64)
    } else {
        0.0
    };

    Ok(KnowledgeSubgraph {
        namespace: ns.to_string(),
        focus_node_id: focus_node_id.map(str::to_string),
        max_hops: hops,
        node_count: n,
        edge_count: m,
        connected_components: components,
        density,
        nodes: sub_nodes,
        edges: sub_edges,
    })
}

fn compute_pagerank_scores(
    nodes: &BTreeMap<String, usize>,
    edges: &[MemoryEdgeRecord],
) -> HashMap<String, f64> {
    let n = nodes.len();
    if n == 0 {
        return HashMap::new();
    }
    let init = 1.0 / (n as f64);
    let damping = 0.85;
    let mut scores: HashMap<String, f64> = nodes.keys().map(|k| (k.clone(), init)).collect();
    let mut out_weight_sum: HashMap<String, f64> = HashMap::new();
    for e in edges {
        *out_weight_sum.entry(e.source_id.clone()).or_insert(0.0) += e.weight;
    }

    for _ in 0..10 {
        let sink_mass: f64 = scores
            .iter()
            .filter(|(id, _)| out_weight_sum.get(*id).copied().unwrap_or(0.0) <= 0.0)
            .map(|(_, &s)| s)
            .sum();
        let base = (1.0 - damping + damping * sink_mass) / (n as f64);
        let mut next: HashMap<String, f64> = nodes.keys().map(|k| (k.clone(), base)).collect();
        for e in edges {
            let denom = out_weight_sum.get(&e.source_id).copied().unwrap_or(1.0);
            let src_score = scores.get(&e.source_id).copied().unwrap_or(0.0);
            if let Some(slot) = next.get_mut(&e.target_id) {
                *slot += damping * src_score * (e.weight / denom);
            }
        }
        scores = next;
    }
    scores
}

fn count_connected_components(
    nodes: &BTreeMap<String, usize>,
    edges: &[MemoryEdgeRecord],
) -> usize {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in edges {
        adj.entry(e.source_id.as_str())
            .or_default()
            .push(e.target_id.as_str());
        adj.entry(e.target_id.as_str())
            .or_default()
            .push(e.source_id.as_str());
    }
    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut components = 0usize;
    for id in nodes.keys() {
        if visited.contains(id.as_str()) {
            continue;
        }
        components += 1;
        let mut q = VecDeque::new();
        visited.insert(id.as_str());
        q.push_back(id.as_str());
        while let Some(u) = q.pop_front() {
            if let Some(nbrs) = adj.get(u) {
                for &v in nbrs {
                    if visited.insert(v) {
                        q.push_back(v);
                    }
                }
            }
        }
    }
    components
}

/// Finds an unweighted shortest relational path between two memory nodes via BFS.
pub fn find_shortest_relation_path(
    store: &ControlPlaneStore,
    from_id: &str,
    to_id: &str,
) -> CpResult<Vec<MemoryEdgeRecord>> {
    if from_id == to_id {
        return Ok(Vec::new());
    }
    let all_edges = {
        let conn = store.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT edge_id, source_id, target_id, relation, weight, evidence, created_at_ms
             FROM cp_memory_edges LIMIT 4000",
        )?;
        let rows = stmt
            .query_map([], map_edge_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let mut adj: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, e) in all_edges.iter().enumerate() {
        adj.entry(e.source_id.clone()).or_default().push(idx);
        adj.entry(e.target_id.clone()).or_default().push(idx);
    }

    let mut prev: HashMap<String, (String, usize)> = HashMap::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut q = VecDeque::new();
    visited.insert(from_id.to_string());
    q.push_back(from_id.to_string());

    let mut found = false;
    while let Some(curr) = q.pop_front() {
        if curr == to_id {
            found = true;
            break;
        }
        if let Some(edge_indices) = adj.get(&curr) {
            for &e_idx in edge_indices {
                let e = &all_edges[e_idx];
                let nxt = if e.source_id == curr {
                    &e.target_id
                } else {
                    &e.source_id
                };
                if visited.insert(nxt.clone()) {
                    prev.insert(nxt.clone(), (curr.clone(), e_idx));
                    q.push_back(nxt.clone());
                }
            }
        }
    }

    if !found {
        return Err(ControlPlaneError::not_found(format!(
            "relation path between `{from_id}` and `{to_id}`"
        )));
    }

    let mut path_edges = Vec::new();
    let mut cursor = to_id.to_string();
    while let Some((parent, e_idx)) = prev.get(&cursor) {
        path_edges.push(all_edges[*e_idx].clone());
        cursor = parent.clone();
        if cursor == from_id {
            break;
        }
    }
    path_edges.reverse();
    Ok(path_edges)
}

/// Renders a `KnowledgeSubgraph` into a concentric radial interactive `<svg>` canvas.
pub fn render_knowledge_subgraph_svg(subgraph: &KnowledgeSubgraph, theme: SvgTheme) -> String {
    let (bg, ring_stroke, text_main, text_muted, edge_col) = match theme {
        SvgTheme::Dark => ("#0b1020", "#1e293b", "#f8fafc", "#94a3b8", "#475569"),
        SvgTheme::Light => ("#f8fafc", "#e2e8f0", "#0f172a", "#475569", "#94a3b8"),
    };
    let w = 860.0_f64;
    let h = 620.0_f64;
    let cx = w * 0.5;
    let cy = h * 0.53;

    let mut by_ring: BTreeMap<usize, Vec<&GraphSubgraphNode>> = BTreeMap::new();
    for gn in &subgraph.nodes {
        by_ring.entry(gn.hop_distance).or_default().push(gn);
    }

    let mut positions: HashMap<String, (f64, f64)> = HashMap::new();
    if subgraph.focus_node_id.is_some() {
        for (&ring_idx, ring_nodes) in &by_ring {
            if ring_idx == 0 && ring_nodes.len() == 1 {
                positions.insert(ring_nodes[0].node.node_id.clone(), (cx, cy));
                continue;
            }
            let radius = 95.0 + (ring_idx as f64) * 82.0;
            let total = ring_nodes.len().max(1);
            for (i, gn) in ring_nodes.iter().enumerate() {
                let angle =
                    (i as f64) * std::f64::consts::TAU / (total as f64) - std::f64::consts::FRAC_PI_2;
                positions.insert(
                    gn.node.node_id.clone(),
                    (cx + radius * angle.cos(), cy + radius * angle.sin()),
                );
            }
        }
    } else {
        let total = subgraph.nodes.len().max(1);
        for (i, gn) in subgraph.nodes.iter().enumerate() {
            let tier = i / 10;
            let radius = if total == 1 {
                0.0
            } else {
                125.0 + (tier as f64) * 88.0
            };
            let slot_in_tier = i % 10;
            let tier_cap = (total - tier * 10).min(10).max(1);
            let angle = (slot_in_tier as f64) * std::f64::consts::TAU / (tier_cap as f64);
            positions.insert(
                gn.node.node_id.clone(),
                (cx + radius * angle.cos(), cy + radius * angle.sin()),
            );
        }
    }

    let mut svg = String::with_capacity(4096 + subgraph.nodes.len() * 380);
    svg.push_str(&format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w:.0} {h:.0}" width="{w:.0}" height="{h:.0}" role="img" aria-label="Knowledge Graph">
<style>
  .kg-title {{ font: 600 15px ui-sans-serif, system-ui, sans-serif; fill: {text_main}; }}
  .kg-meta {{ font: 500 11px ui-monospace, SFMono-Regular, monospace; fill: {text_muted}; }}
  .kg-lbl {{ font: 600 11px ui-sans-serif, system-ui, sans-serif; fill: {text_main}; }}
  .kg-rel {{ font: 500 9.5px ui-monospace, SFMono-Regular, monospace; fill: {text_muted}; }}
  .kg-node {{ cursor: pointer; }}
</style>
<rect width="100%" height="100%" rx="12" fill="{bg}" />
<text x="24" y="28" class="kg-title">Memory &amp; Knowledge Graph • {ns}</text>
<text x="24" y="45" class="kg-meta">nodes={nc} • edges={ec} • components={cc} • density={den:.3}</text>
"#,
        ns = xml_escape(&subgraph.namespace),
        nc = subgraph.node_count,
        ec = subgraph.edge_count,
        cc = subgraph.connected_components,
        den = subgraph.density,
    ));

    for r in [95.0, 177.0, 259.0] {
        svg.push_str(&format!(
            "<circle cx=\"{cx:.1}\" cy=\"{cy:.1}\" r=\"{r:.1}\" fill=\"none\" stroke=\"{ring_stroke}\" stroke-dasharray=\"3,5\" />\n"
        ));
    }

    svg.push_str("<g class=\"kg-edges\">\n");
    for edge in &subgraph.edges {
        if let (Some(&(sx, sy)), Some(&(tx, ty))) =
            (positions.get(&edge.source_id), positions.get(&edge.target_id))
        {
            let stroke_w = (1.1 + edge.weight.min(3.0) * 0.4).min(2.8);
            svg.push_str(&format!(
                "  <line x1=\"{sx:.1}\" y1=\"{sy:.1}\" x2=\"{tx:.1}\" y2=\"{ty:.1}\" stroke=\"{edge_col}\" stroke-width=\"{stroke_w:.1}\" />\n"
            ));
            let mx = (sx + tx) * 0.5;
            let my = (sy + ty) * 0.5 - 4.0;
            svg.push_str(&format!(
                "  <text x=\"{mx:.1}\" y=\"{my:.1}\" text-anchor=\"middle\" class=\"kg-rel\">{}</text>\n",
                xml_escape(&edge.relation)
            ));
        }
    }
    svg.push_str("</g>\n<g class=\"kg-nodes\">\n");

    for gn in &subgraph.nodes {
        let Some(&(nx, ny)) = positions.get(&gn.node.node_id) else {
            continue;
        };
        let fill = kind_node_color(&gn.node.kind);
        let radius = (12.0 + gn.node.importance * 10.0 + gn.authority_score * 18.0).clamp(12.0, 28.0);
        svg.push_str(&format!(
            r#"  <g class="kg-node" data-node-id="{id}" transform="translate({nx:.1},{ny:.1})">
    <title>{tip}</title>
    <circle r="{radius:.1}" fill="{fill}" fill-opacity="0.24" stroke="{fill}" stroke-width="2" />
    <circle r="4.5" fill="{fill}" />
    <text y="{ly:.1}" text-anchor="middle" class="kg-lbl">{lbl}</text>
  </g>
"#,
            id = xml_escape(&gn.node.node_id),
            tip = xml_escape(&format!(
                "[{}] {} (importance={:.2}, authority={:.3})",
                gn.node.kind, gn.node.label, gn.node.importance, gn.authority_score
            )),
            ly = radius + 13.0,
            lbl = xml_escape(&gn.node.label),
        ));
    }

    svg.push_str("</g>\n</svg>\n");
    svg
}

fn kind_node_color(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "person" | "user" | "contact" => "#38bdf8",
        "project" | "repo" | "task" => "#a855f7",
        "preference" | "rule" | "policy" => "#f59e0b",
        "episode" | "event" => "#10b981",
        _ => "#6366f1",
    }
}

pub fn register_memory_schemas(registry: &mut OpenApiSchemaRegistry) {
    registry.register_tag(
        "studio_memory",
        "Memory & knowledge-graph explorer, hybrid BM25/recency search, PageRank subgraphs, and SVG rendering",
    );
    registry.register_schema(
        "MemoryNodeRecord",
        json!({
            "type": "object",
            "required": ["node_id", "namespace", "kind", "label", "content", "importance"],
            "properties": {
                "node_id": { "type": "string" },
                "namespace": { "type": "string" },
                "kind": { "type": "string" },
                "label": { "type": "string" },
                "summary": { "type": "string" },
                "content": { "type": "string" },
                "importance": { "type": "number", "minimum": 0.0, "maximum": 1.0 }
            }
        }),
    );
}

pub fn register_memory_routes(router: &mut Router<ControlPlaneState>) {
    router
        .get("/api/v1/studio/memory/nodes", handle_list_memory_nodes)
        .operation_id("list_memory_nodes")
        .summary("List memory and knowledge-graph nodes with namespace and kind filters")
        .tag("studio_memory")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("namespace", ParamScalarType::String, false, "Memory namespace")
        .query_param("kind", ParamScalarType::String, false, "Entity kind filter")
        .query_param("q", ParamScalarType::String, false, "Substring filter");

    router
        .post("/api/v1/studio/memory/nodes", handle_upsert_memory_node)
        .operation_id("upsert_memory_node")
        .summary("Create or update a memory node in the knowledge graph")
        .tag("studio_memory")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator))
        .response_schema("MemoryNodeRecord", HttpStatus::CREATED, "Persisted memory node");

    router
        .delete("/api/v1/studio/memory/nodes/:node_id", handle_delete_memory_node)
        .operation_id("delete_memory_node")
        .summary("Delete a memory node and cascade incident knowledge edges")
        .tag("studio_memory")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .post("/api/v1/studio/memory/edges", handle_create_memory_edge)
        .operation_id("create_memory_edge")
        .summary("Link two memory nodes with a weighted semantic relation")
        .tag("studio_memory")
        .auth(AuthPolicy::RequireRole(AccessRole::Operator));

    router
        .get("/api/v1/studio/memory/search", handle_search_memory)
        .operation_id("search_memory_hybrid")
        .summary("Hybrid BM25 lexical + importance + exponential recency memory search")
        .tag("studio_memory")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("q", ParamScalarType::String, true, "Search query")
        .query_param("namespace", ParamScalarType::String, false, "Optional namespace")
        .query_param("limit", ParamScalarType::Integer, false, "Max results");

    router
        .get("/api/v1/studio/memory/subgraph", handle_get_subgraph)
        .operation_id("get_knowledge_subgraph")
        .summary("Extract a k-hop BFS neighborhood subgraph with PageRank authority scores")
        .tag("studio_memory")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("namespace", ParamScalarType::String, false, "Namespace")
        .query_param("focus_id", ParamScalarType::String, false, "Optional center node ID")
        .query_param("hops", ParamScalarType::Integer, false, "BFS depth (1..4)");

    router
        .get("/api/v1/studio/memory/shortest-path", handle_shortest_path)
        .operation_id("find_knowledge_shortest_path")
        .summary("Compute the shortest relational path between two memory entities")
        .tag("studio_memory")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .query_param("from", ParamScalarType::String, true, "Origin node ID")
        .query_param("to", ParamScalarType::String, true, "Target node ID");

    router
        .get("/api/v1/studio/memory/graph.svg", handle_render_memory_svg)
        .operation_id("render_knowledge_graph_svg")
        .summary("Render a concentric radial knowledge-graph SVG component")
        .tag("studio_memory")
        .auth(AuthPolicy::RequireRole(AccessRole::Viewer))
        .custom_response("string", "image/svg+xml", HttpStatus::OK, "Knowledge-graph SVG");
}

async fn handle_list_memory_nodes(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<PaginatedEnvelope<MemoryNodeRecord>> {
    let page = ctx.pagination(25, 100)?;
    let mut wb = SqlWhereBuilder::new();
    wb.push_eq_text("namespace", ctx.request.query.get("namespace"));
    wb.push_eq_text("kind", ctx.request.query.get("kind"));
    wb.push_like_any(&["label", "summary", "content"], ctx.request.query.get("q"));

    let where_clause = wb.where_sql();
    let count_sql = format!("SELECT COUNT(*) FROM cp_memory_nodes{where_clause}");
    let (query_params, lim_idx, off_idx) = wb.params_with_limit_offset(page.limit, page.offset);
    let list_sql = format!(
        "SELECT node_id, namespace, kind, label, summary, content,
                importance, access_count, tags_json, created_at_ms, updated_at_ms
         FROM cp_memory_nodes{where_clause}
         ORDER BY importance DESC, updated_at_ms DESC
         LIMIT ?{lim_idx} OFFSET ?{off_idx}"
    );

    let (items, total) = {
        let conn = ctx.state.store.lock_conn();
        let total_i64: i64 = conn.query_row(
            &count_sql,
            params_from_iter(wb.params_slice().iter()),
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(&list_sql)?;
        let rows = stmt
            .query_map(params_from_iter(query_params.iter()), map_node_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        (rows, u64::try_from(total_i64.max(0)).unwrap_or(0))
    };

    let next_offset = page.offset + items.len();
    let has_more = (next_offset as u64) < total;
    let meta = PageMeta {
        limit: page.limit,
        offset: page.offset,
        returned: items.len(),
        total_estimate: Some(total),
        has_more,
        next_cursor: has_more.then(|| CursorToken::from_offset(next_offset).encode()),
    };
    Ok(PaginatedEnvelope::new(items, meta, ctx.request_id()))
}

async fn handle_upsert_memory_node(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<MemoryNodeRecord>> {
    let req: UpsertMemoryNodeRequest = ctx.json()?;
    let kind = req.kind.trim();
    let label = req.label.trim();
    if kind.is_empty() || label.is_empty() {
        return Err(ControlPlaneError::bad_request(
            "memory node `kind` and `label` must be non-empty",
        ));
    }
    let node_id = req
        .node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("mem_{}", Uuid::new_v4().simple()));
    let ns = req
        .namespace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let summary = req
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| req.content.chars().take(140).collect());
    let importance = req.importance.unwrap_or(0.5).clamp(0.0, 1.0);
    let tags_json = encode_json_string_vec(&req.tags);
    let now = now_epoch_ms();

    {
        let conn = ctx.state.store.lock_conn();
        conn.execute(
            "INSERT INTO cp_memory_nodes (
                node_id, namespace, kind, label, summary, content,
                importance, access_count, tags_json, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?9)
             ON CONFLICT(node_id) DO UPDATE SET
                namespace = excluded.namespace,
                kind = excluded.kind,
                label = excluded.label,
                summary = excluded.summary,
                content = excluded.content,
                importance = excluded.importance,
                tags_json = excluded.tags_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                node_id,
                ns,
                kind,
                label,
                summary,
                req.content,
                importance,
                tags_json,
                now,
            ],
        )?;
    }

    let saved = {
        let conn = ctx.state.store.lock_conn();
        conn.query_row(
            "SELECT node_id, namespace, kind, label, summary, content,
                    importance, access_count, tags_json, created_at_ms, updated_at_ms
             FROM cp_memory_nodes WHERE node_id = ?1",
            [&node_id],
            map_node_row,
        )?
    };
    Ok(CreatedEnvelope::new(saved, ctx.request_id(), None))
}

async fn handle_delete_memory_node(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let node_id = ctx.path_param("node_id")?.to_string();
    let deleted = {
        let conn = ctx.state.store.lock_conn();
        conn.execute("DELETE FROM cp_memory_nodes WHERE node_id = ?1", [&node_id])?
    };
    if deleted == 0 {
        return Err(ControlPlaneError::not_found(format!(
            "memory node `{node_id}`"
        )));
    }
    Ok(ApiEnvelope::new(
        json!({ "deleted": true, "node_id": node_id }),
        ctx.request_id(),
    ))
}

async fn handle_create_memory_edge(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<CreatedEnvelope<MemoryEdgeRecord>> {
    let req: CreateMemoryEdgeRequest = ctx.json()?;
    let rel = req.relation.trim();
    if rel.is_empty() || req.source_id == req.target_id {
        return Err(ControlPlaneError::bad_request(
            "relation must be non-empty and connect two distinct memory nodes",
        ));
    }
    let edge_id = format!("edge_{}", Uuid::new_v4().simple());
    let weight = req.weight.unwrap_or(1.0).clamp(0.05, 10.0);
    let evidence = req.evidence.unwrap_or_default();
    let now = now_epoch_ms();

    {
        let conn = ctx.state.store.lock_conn();
        let endpoints: i64 = conn.query_row(
            "SELECT COUNT(*) FROM cp_memory_nodes WHERE node_id IN (?1, ?2)",
            params![req.source_id, req.target_id],
            |r| r.get(0),
        )?;
        if endpoints < 2 {
            return Err(ControlPlaneError::not_found(
                "source or target memory node",
            ));
        }
        conn.execute(
            "INSERT INTO cp_memory_edges (
                edge_id, source_id, target_id, relation, weight, evidence, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                edge_id,
                req.source_id,
                req.target_id,
                rel,
                weight,
                evidence,
                now,
            ],
        )?;
    }

    Ok(CreatedEnvelope::new(
        MemoryEdgeRecord {
            edge_id,
            source_id: req.source_id,
            target_id: req.target_id,
            relation: rel.to_string(),
            weight,
            evidence,
            created_at_ms: now,
        },
        ctx.request_id(),
        None,
    ))
}

async fn handle_search_memory(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let q = ctx.request.query.get("q").unwrap_or("").trim();
    let ns = ctx.request.query.get("namespace");
    let limit = ctx
        .request
        .query
        .get_parsed::<usize>("limit")?
        .unwrap_or(20);

    let candidates = {
        let conn = ctx.state.store.lock_conn();
        let mut wb = SqlWhereBuilder::new();
        wb.push_eq_text("namespace", ns);
        let sql = format!(
            "SELECT node_id, namespace, kind, label, summary, content,
                    importance, access_count, tags_json, created_at_ms, updated_at_ms
             FROM cp_memory_nodes{} LIMIT 1000",
            wb.where_sql()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(wb.params_slice().iter()), map_node_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let hits = rank_memory_candidates(candidates, q, now_epoch_ms(), limit);
    if !hits.is_empty() {
        let conn = ctx.state.store.lock_conn();
        for hit in &hits {
            let _ = conn.execute(
                "UPDATE cp_memory_nodes SET access_count = access_count + 1 WHERE node_id = ?1",
                [&hit.node.node_id],
            );
        }
    }

    Ok(ApiEnvelope::new(
        json!({
            "query": q,
            "count": hits.len(),
            "hits": hits,
        }),
        ctx.request_id(),
    ))
}

async fn handle_get_subgraph(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<KnowledgeSubgraph>> {
    let ns = ctx.request.query.get("namespace");
    let focus = ctx.request.query.get("focus_id");
    let hops = ctx.request.query.get_parsed::<usize>("hops")?.unwrap_or(2);
    let max_nodes = ctx
        .request
        .query
        .get_parsed::<usize>("max_nodes")?
        .unwrap_or(60);
    let sub = extract_knowledge_subgraph(&ctx.state.store, ns, focus, hops, max_nodes)?;
    Ok(ApiEnvelope::new(sub, ctx.request_id()))
}

async fn handle_shortest_path(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<ApiEnvelope<Value>> {
    let from = ctx
        .request
        .query
        .get("from")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ControlPlaneError::single_violation("from", "required", "missing `from`"))?;
    let to = ctx
        .request
        .query
        .get("to")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ControlPlaneError::single_violation("to", "required", "missing `to`"))?;
    let edges = find_shortest_relation_path(&ctx.state.store, from, to)?;
    Ok(ApiEnvelope::new(
        json!({
            "from": from,
            "to": to,
            "hops": edges.len(),
            "edges": edges,
        }),
        ctx.request_id(),
    ))
}

async fn handle_render_memory_svg(
    ctx: RequestContext<ControlPlaneState>,
) -> CpResult<HttpResponse> {
    let ns = ctx.request.query.get("namespace");
    let focus = ctx.request.query.get("focus_id");
    let hops = ctx.request.query.get_parsed::<usize>("hops")?.unwrap_or(2);
    let theme = SvgTheme::parse(ctx.request.query.get("theme"));
    let sub = extract_knowledge_subgraph(&ctx.state.store, ns, focus, hops, 48)?;
    let svg = render_knowledge_subgraph_svg(&sub, theme);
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
    fn hybrid_memory_search_and_pagerank_subgraph_work() {
        let store = ControlPlaneStore::open_in_memory().unwrap();
        let now = now_epoch_ms();
        {
            let conn = store.lock_conn();
            for (id, lbl, content, imp) in [
                ("n1", "Rust Tokio Runtime", "Async event loop and TCP listener", 0.9),
                ("n2", "SSE Broadcast Hub", "Ring buffer Last-Event-ID replay on Tokio", 0.8),
                ("n3", "Cron Scheduler", "IANA DST wall clock evaluation", 0.6),
            ] {
                conn.execute(
                    "INSERT INTO cp_memory_nodes (node_id, namespace, kind, label, summary, content, importance, created_at_ms, updated_at_ms)
                     VALUES (?1, 'default', 'concept', ?2, ?3, ?3, ?4, ?5, ?5)",
                    params![id, lbl, content, imp, now],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO cp_memory_edges (edge_id, source_id, target_id, relation, weight, evidence, created_at_ms)
                 VALUES ('e1', 'n2', 'n1', 'depends_on', 1.5, 'async runtime', ?1),
                        ('e2', 'n3', 'n1', 'runs_on', 1.0, 'timer loop', ?1)",
                [now],
            )
            .unwrap();
        }

        let sub = extract_knowledge_subgraph(&store, Some("default"), Some("n2"), 2, 20).unwrap();
        assert_eq!(sub.node_count, 3);
        // n1 has two incoming edges -> highest PageRank authority!
        let n1_auth = sub
            .nodes
            .iter()
            .find(|n| n.node.node_id == "n1")
            .unwrap()
            .authority_score;
        let n3_auth = sub
            .nodes
            .iter()
            .find(|n| n.node.node_id == "n3")
            .unwrap()
            .authority_score;
        assert!(n1_auth > n3_auth);

        let path = find_shortest_relation_path(&store, "n2", "n3").unwrap();
        assert_eq!(path.len(), 2);
    }
}
