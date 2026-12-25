use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::workflow_graph::graph::CompiledGraphPlan;
use crate::workflow_graph::pregel::WorkflowExecutionReport;
use crate::workflow_graph::types::{NodeId, RunStatus};

/// Diagram orientation for Mermaid and Graphviz DOT exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagramDirection {
    #[default]
    TopDown,
    LeftToRight,
}

impl DiagramDirection {
    fn mermaid_code(self) -> &'static str {
        match self {
            Self::TopDown => "TD",
            Self::LeftToRight => "LR",
        }
    }

    fn dot_rankdir(self) -> &'static str {
        match self {
            Self::TopDown => "TB",
            Self::LeftToRight => "LR",
        }
    }
}

/// Runtime telemetry badge overlaid onto a vertex during post-run or mid-run rendering.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeVisualOverlay {
    pub invocations: u64,
    pub cumulative_duration_ms: u64,
    pub failed: bool,
    pub interrupted: bool,
    pub active_frontier: bool,
}

/// Styling and structural flags controlling Mermaid and Graphviz DOT graph serialization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphVisualizerOptions {
    pub direction: DiagramDirection,
    pub cluster_cyclic_components: bool,
    pub show_node_metadata: bool,
    pub include_channel_summary_comment: bool,
    pub overlays: BTreeMap<NodeId, NodeVisualOverlay>,
}

impl GraphVisualizerOptions {
    pub fn new() -> Self {
        Self {
            direction: DiagramDirection::TopDown,
            cluster_cyclic_components: true,
            show_node_metadata: true,
            include_channel_summary_comment: true,
            overlays: BTreeMap::new(),
        }
    }

    pub fn with_direction(mut self, direction: DiagramDirection) -> Self {
        self.direction = direction;
        self
    }

    pub fn with_execution_report<S>(mut self, report: &WorkflowExecutionReport<S>) -> Self {
        for step in &report.supersteps {
            for nm in &step.node_metrics {
                let entry = self.overlays.entry(nm.node_id.clone()).or_default();
                entry.invocations += 1;
                entry.cumulative_duration_ms =
                    entry.cumulative_duration_ms.saturating_add(nm.duration_ms);
                if !nm.succeeded {
                    entry.failed = true;
                }
            }
        }
        if report.status == RunStatus::Interrupted
            && let Some(intr) = &report.checkpoint.pending_interrupt
        {
            self.overlays
                .entry(intr.node_id.clone())
                .or_default()
                .interrupted = true;
        }
        for active in &report.checkpoint.frontier {
            self.overlays
                .entry(active.clone())
                .or_default()
                .active_frontier = true;
        }
        self
    }
}

/// Pure-Rust Mermaid (`flowchart`) and Graphviz (`DOT`) topology & execution serializer.
pub struct GraphVisualizer;

impl GraphVisualizer {
    /// Serializes `plan` into a GitHub/Markdown-compatible Mermaid `flowchart` diagram.
    pub fn to_mermaid(plan: &CompiledGraphPlan, opts: &GraphVisualizerOptions) -> String {
        let mut out = String::with_capacity(1024);
        let _ = writeln!(out, "flowchart {}", opts.direction.mermaid_code());

        if opts.include_channel_summary_comment {
            let ch_list: Vec<String> = plan
                .channel_prototype
                .channels()
                .iter()
                .map(|(k, c)| format!("{}:{}", k.as_str(), c.kind()))
                .collect();
            if !ch_list.is_empty() {
                let _ = writeln!(
                    out,
                    "    %% Channels: {}",
                    sanitize_mermaid_text(&ch_list.join(", "))
                );
            }
        }

        // Track which nodes belong to cyclic SCCs so non-clustered nodes render at root level.
        let mut clustered_nodes = BTreeSet::new();
        if opts.cluster_cyclic_components {
            for comp in &plan.topology.cyclic_components {
                let _ = writeln!(
                    out,
                    "    subgraph scc_{} [\"Cycle Group {}\"]",
                    comp.component_id, comp.component_id
                );
                for member in &comp.members {
                    if !member.is_sentinel() {
                        clustered_nodes.insert(member.clone());
                        Self::write_mermaid_node(&mut out, "        ", member, plan, opts);
                    }
                }
                let _ = writeln!(out, "    end");
            }
        }

        let start_id = mermaid_ident(&NodeId::start());
        let end_id = mermaid_ident(&NodeId::end());
        let _ = writeln!(out, "    {start_id}([\"__start__\"])");

        for node_id in plan.nodes.keys() {
            if !clustered_nodes.contains(node_id) {
                Self::write_mermaid_node(&mut out, "    ", node_id, plan, opts);
            }
        }
        let _ = writeln!(out, "    {end_id}(((\"__end__\")))");

        let back_edges: BTreeSet<(NodeId, NodeId)> = plan
            .topology
            .feedback_back_edges
            .iter()
            .cloned()
            .collect();

        // Static edges
        for edges in plan.static_out_edges.values() {
            for edge in edges {
                let from_m = mermaid_ident(&edge.from);
                let to_m = mermaid_ident(&edge.to);
                let is_back = back_edges.contains(&(edge.from.clone(), edge.to.clone()));
                let arrow = if is_back { "-.->" } else { "-->" };
                match &edge.label {
                    Some(lbl) => {
                        let clean = sanitize_mermaid_text(lbl);
                        let _ = writeln!(out, "    {from_m} {arrow}|\"{clean}\"| {to_m}");
                    }
                    None => {
                        let _ = writeln!(out, "    {from_m} {arrow} {to_m}");
                    }
                }
            }
        }

        // Conditional edge groups
        for groups in plan.conditional_out_edges.values() {
            for group in groups {
                let src_m = mermaid_ident(&group.source);
                for (branch_key, target) in &group.branches {
                    let dst_m = mermaid_ident(target);
                    let clean_key = sanitize_mermaid_text(branch_key);
                    let _ = writeln!(out, "    {src_m} -.->|\"{clean_key}\"| {dst_m}");
                }
            }
        }

        // Multi-source barrier join gates rendered as hexagon rendezvous nodes
        for (idx, barrier) in plan.barrier_edges.iter().enumerate() {
            let gate_id = format!("barrier_gate_{idx}");
            let gate_label = sanitize_mermaid_text(&barrier.barrier_id);
            let _ = writeln!(out, "    {gate_id}{{{{\"join:{gate_label}\"}}}}");
            for src in &barrier.sources {
                let _ = writeln!(out, "    {} ===> {gate_id}", mermaid_ident(src));
            }
            let _ = writeln!(out, "    {gate_id} ===> {}", mermaid_ident(&barrier.target));
        }

        // Status classes when execution overlays are supplied
        if !opts.overlays.is_empty() {
            let _ = writeln!(
                out,
                "    classDef executed fill:#dcfce7,stroke:#15803d,stroke-width:2px,color:#14532d;"
            );
            let _ = writeln!(
                out,
                "    classDef interrupted fill:#fef9c3,stroke:#ca8a04,stroke-width:3px,color:#713f12;"
            );
            let _ = writeln!(
                out,
                "    classDef failed fill:#fee2e2,stroke:#b91c1c,stroke-width:3px,color:#7f1d1d;"
            );
            let _ = writeln!(
                out,
                "    classDef frontier fill:#dbeafe,stroke:#1d4ed8,stroke-width:3px,color:#1e3a8a;"
            );

            for (node_id, ov) in &opts.overlays {
                let id_m = mermaid_ident(node_id);
                let class_name = if ov.failed {
                    Some("failed")
                } else if ov.interrupted {
                    Some("interrupted")
                } else if ov.active_frontier {
                    Some("frontier")
                } else if ov.invocations > 0 {
                    Some("executed")
                } else {
                    None
                };
                if let Some(cls) = class_name {
                    let _ = writeln!(out, "    class {id_m} {cls};");
                }
            }
        }

        out
    }

    fn write_mermaid_node(
        out: &mut String,
        indent: &str,
        node_id: &NodeId,
        plan: &CompiledGraphPlan,
        opts: &GraphVisualizerOptions,
    ) {
        let id_m = mermaid_ident(node_id);
        let label = sanitize_mermaid_text(&Self::compose_node_label(node_id, plan, opts));
        let has_cond = plan.conditional_out_edges.contains_key(node_id);
        if has_cond {
            let _ = writeln!(out, "{indent}{id_m}{{\"{label}\"}}");
        } else {
            let _ = writeln!(out, "{indent}{id_m}[\"{label}\"]");
        }
    }

    /// Serializes `plan` into a standard Graphviz `DOT` directed graph specification.
    pub fn to_graphviz_dot(plan: &CompiledGraphPlan, opts: &GraphVisualizerOptions) -> String {
        let mut out = String::with_capacity(1024);
        let wf_escaped = escape_dot_string(plan.workflow_id.as_str());
        let _ = writeln!(out, "digraph \"{wf_escaped}\" {{");
        let _ = writeln!(out, "    rankdir={};", opts.direction.dot_rankdir());
        let _ = writeln!(
            out,
            "    node [fontname=\"Helvetica\", fontsize=11, shape=box, style=\"rounded,filled\", fillcolor=\"#f8fafc\", color=\"#475569\"];"
        );
        let _ = writeln!(out, "    edge [fontname=\"Helvetica\", fontsize=10];");

        let _ = writeln!(
            out,
            "    \"__start__\" [shape=oval, fillcolor=\"#e2e8f0\", style=\"filled,bold\"];"
        );
        let _ = writeln!(
            out,
            "    \"__end__\" [shape=doublecircle, fillcolor=\"#e2e8f0\", style=\"filled,bold\"];"
        );

        let mut clustered = BTreeSet::new();
        if opts.cluster_cyclic_components {
            for comp in &plan.topology.cyclic_components {
                let _ = writeln!(out, "    subgraph cluster_scc_{} {{", comp.component_id);
                let _ = writeln!(
                    out,
                    "        label=\"Cycle Loop {}\"; style=\"rounded,dashed\"; color=\"#6366f1\";",
                    comp.component_id
                );
                for member in &comp.members {
                    if !member.is_sentinel() {
                        clustered.insert(member.clone());
                        Self::write_dot_node(&mut out, "        ", member, plan, opts);
                    }
                }
                let _ = writeln!(out, "    }}");
            }
        }

        for node_id in plan.nodes.keys() {
            if !clustered.contains(node_id) {
                Self::write_dot_node(&mut out, "    ", node_id, plan, opts);
            }
        }

        let back_edges: BTreeSet<(NodeId, NodeId)> = plan
            .topology
            .feedback_back_edges
            .iter()
            .cloned()
            .collect();

        for edges in plan.static_out_edges.values() {
            for edge in edges {
                let src = escape_dot_string(edge.from.as_str());
                let dst = escape_dot_string(edge.to.as_str());
                let is_back = back_edges.contains(&(edge.from.clone(), edge.to.clone()));
                let mut attrs = Vec::new();
                if let Some(lbl) = &edge.label {
                    attrs.push(format!("label=\"{}\"", escape_dot_string(lbl)));
                }
                if is_back {
                    attrs.push("style=\"dashed\"".to_owned());
                    attrs.push("color=\"#6366f1\"".to_owned());
                }
                if attrs.is_empty() {
                    let _ = writeln!(out, "    \"{src}\" -> \"{dst}\";");
                } else {
                    let _ = writeln!(out, "    \"{src}\" -> \"{dst}\" [{}];", attrs.join(", "));
                }
            }
        }

        for groups in plan.conditional_out_edges.values() {
            for group in groups {
                let src = escape_dot_string(group.source.as_str());
                for (branch, target) in &group.branches {
                    let dst = escape_dot_string(target.as_str());
                    let b_esc = escape_dot_string(branch);
                    let _ = writeln!(
                        out,
                        "    \"{src}\" -> \"{dst}\" [label=\"{b_esc}\", style=\"dotted\", color=\"#0284c7\"];"
                    );
                }
            }
        }

        for (idx, barrier) in plan.barrier_edges.iter().enumerate() {
            let gate = format!("__barrier_{idx}");
            let b_lbl = escape_dot_string(&barrier.barrier_id);
            let _ = writeln!(
                out,
                "    \"{gate}\" [label=\"join:{b_lbl}\", shape=hexagon, fillcolor=\"#ede9fe\", color=\"#7c3aed\"];"
            );
            for src in &barrier.sources {
                let s_esc = escape_dot_string(src.as_str());
                let _ = writeln!(out, "    \"{s_esc}\" -> \"{gate}\" [penwidth=2.0];");
            }
            let t_esc = escape_dot_string(barrier.target.as_str());
            let _ = writeln!(out, "    \"{gate}\" -> \"{t_esc}\" [penwidth=2.0];");
        }

        let _ = writeln!(out, "}}");
        out
    }

    fn write_dot_node(
        out: &mut String,
        indent: &str,
        node_id: &NodeId,
        plan: &CompiledGraphPlan,
        opts: &GraphVisualizerOptions,
    ) {
        let name = escape_dot_string(node_id.as_str());
        let label = escape_dot_string(&Self::compose_node_label(node_id, plan, opts));
        let fill = match opts.overlays.get(node_id) {
            Some(ov) if ov.failed => "#fee2e2",
            Some(ov) if ov.interrupted => "#fef9c3",
            Some(ov) if ov.active_frontier => "#dbeafe",
            Some(ov) if ov.invocations > 0 => "#dcfce7",
            _ => "#f8fafc",
        };
        let shape = if plan.conditional_out_edges.contains_key(node_id) {
            "diamond"
        } else {
            "box"
        };
        let _ = writeln!(
            out,
            "{indent}\"{name}\" [label=\"{label}\", shape={shape}, fillcolor=\"{fill}\"];"
        );
    }

    fn compose_node_label(
        node_id: &NodeId,
        plan: &CompiledGraphPlan,
        opts: &GraphVisualizerOptions,
    ) -> String {
        let mut label = node_id.as_str().to_owned();
        if opts.show_node_metadata
            && let Some(reg) = plan.nodes.get(node_id)
        {
            if reg.metadata.priority != 0 {
                let _ = write!(label, " [p={}]", reg.metadata.priority);
            }
            if !reg.metadata.tags.is_empty() {
                let tags: Vec<&str> = reg.metadata.tags.iter().map(String::as_str).collect();
                let _ = write!(label, " #{}", tags.join(","));
            }
        }
        if let Some(ov) = opts.overlays.get(node_id)
            && ov.invocations > 0
        {
            let _ = write!(label, " ({}x, {}ms)", ov.invocations, ov.cumulative_duration_ms);
        }
        label
    }
}

fn mermaid_ident(node_id: &NodeId) -> String {
    if node_id.is_start() {
        return " node_start".trim().to_owned();
    }
    if node_id.is_end() {
        return "node_end".to_owned();
    }
    let mut out = String::from("n_");
    for ch in node_id.as_str().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

fn sanitize_mermaid_text(raw: &str) -> String {
    raw.replace('"', "'")
        .replace(['<', '>'], "")
        .replace('\n', " ")
}

fn escape_dot_string(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::graph::StateGraph;
    use crate::workflow_graph::types::NodeMetadata;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    struct VizState {
        step: u32,
    }

    #[tokio::test]
    async fn mermaid_and_dot_serializers_render_cycles_barriers_and_live_execution_overlays() {
        let mut g = StateGraph::<VizState>::new("viz_agent_loop").unwrap();
        g.add_node_with_meta(
            "planner",
            NodeMetadata::new().with_priority(5).with_tag("llm"),
            |mut s, _req| async move {
                s.step += 1;
                Ok(s)
            },
        )
        .unwrap()
        .add_node("tool_a", |s, _req| async move { Ok(s) })
        .unwrap()
        .add_node("tool_b", |s, _req| async move { Ok(s) })
        .unwrap()
        .add_node("joiner", |s, _req| async move { Ok(s) })
        .unwrap()
        .add_entry_edge("planner")
        .unwrap()
        .add_conditional_edges(
            "planner",
            |s: &VizState| {
                if s.step >= 2 {
                    Ok("finish")
                } else {
                    Ok("fanout")
                }
            },
            [("fanout", "tool_a"), ("finish", "__end__")],
        )
        .unwrap()
        .add_edge("tool_a", "tool_b")
        .unwrap()
        .add_barrier_edge(["tool_a", "tool_b"], "joiner")
        .unwrap()
        .add_edge("joiner", "planner")
        .unwrap();

        let compiled = g.compile().unwrap();
        let report = compiled.run(VizState::default()).await.unwrap();
        let opts = GraphVisualizerOptions::new()
            .with_direction(DiagramDirection::LeftToRight)
            .with_execution_report(&report);

        let mermaid = GraphVisualizer::to_mermaid(compiled.plan(), &opts);
        assert!(mermaid.contains("flowchart LR"));
        assert!(mermaid.contains("subgraph scc_0"));
        assert!(mermaid.contains("barrier_gate_0"));
        assert!(mermaid.contains("class n_planner executed;"));

        let dot = GraphVisualizer::to_graphviz_dot(compiled.plan(), &opts);
        assert!(dot.contains("digraph \"viz_agent_loop\""));
        assert!(dot.contains("subgraph cluster_scc_0"));
        assert!(dot.contains("shape=hexagon"));
        assert!(dot.contains("2x,"));
    }
}
