use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::dag::{DagNodeStatus, DynamicTaskDag};
use crate::autonomy_loop::htn::decomposer::DecompositionTree;
use crate::autonomy_loop::htn::scheduler::CriticalPathReport;

/// Ranked bottleneck descriptor highlighting high-fanout or zero-float critical tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BottleneckNode {
    pub node_id: String,
    pub operator_name: String,
    pub fan_out: usize,
    pub duration_ms: u64,
    pub total_float_ms: u64,
    pub bottleneck_score: f64,
}

/// Structural telemetry and visualization snapshot over an HTN decomposition + execution DAG.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanInspectionReport {
    pub total_tree_nodes: usize,
    pub max_tree_depth: usize,
    pub total_dag_tasks: usize,
    pub completed_tasks: usize,
    pub ready_tasks: usize,
    pub blocked_or_failed_tasks: usize,
    pub causal_link_count: usize,
    pub total_cost_units: u64,
    pub completion_ratio: f64,
    pub top_bottlenecks: Vec<BottleneckNode>,
}

/// Static and live structural analyzer for HTN plans and execution DAGs.
#[derive(Debug, Clone, Default)]
pub struct HtnPlanInspector;

impl HtnPlanInspector {
    pub fn inspect(
        tree: &DecompositionTree,
        dag: &DynamicTaskDag,
        cpm: &CriticalPathReport,
    ) -> PlanInspectionReport {
        let max_tree_depth = tree.nodes.values().map(|n| n.depth).max().unwrap_or(0);
        let total_dag_tasks = dag.len();
        let mut completed_tasks = 0usize;
        let mut ready_tasks = 0usize;
        let mut blocked_or_failed_tasks = 0usize;
        let mut total_cost_units = 0u64;
        let mut bottlenecks = Vec::new();

        for (id, node) in dag.nodes() {
            total_cost_units += u64::from(node.cost_units);
            match node.status {
                DagNodeStatus::Succeeded | DagNodeStatus::Skipped => completed_tasks += 1,
                DagNodeStatus::Ready => ready_tasks += 1,
                DagNodeStatus::Blocked | DagNodeStatus::Failed => blocked_or_failed_tasks += 1,
                _ => {}
            }

            if !node.status.is_terminal() {
                let fan_out = dag.successors_of(id).len();
                let dur = node.effective_duration_ms();
                let float_ms = cpm
                    .metrics_by_node
                    .get(id)
                    .map_or(0, |m| m.total_float_ms);
                let criticality_mult = if float_ms == 0 {
                    2.0
                } else {
                    1.0 / (1.0 + (float_ms as f64 / 1_000.0))
                };
                let score = (dur as f64) * (1.0 + 0.5 * (fan_out as f64)) * criticality_mult;
                bottlenecks.push(BottleneckNode {
                    node_id: id.clone(),
                    operator_name: node.operator_name.clone(),
                    fan_out,
                    duration_ms: dur,
                    total_float_ms: float_ms,
                    bottleneck_score: score,
                });
            }
        }

        bottlenecks.sort_by(|a, b| {
            b.bottleneck_score
                .partial_cmp(&a.bottleneck_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
        bottlenecks.truncate(5);

        let completion_ratio = if total_dag_tasks == 0 {
            1.0
        } else {
            completed_tasks as f64 / total_dag_tasks as f64
        };

        PlanInspectionReport {
            total_tree_nodes: tree.nodes.len(),
            max_tree_depth,
            total_dag_tasks,
            completed_tasks,
            ready_tasks,
            blocked_or_failed_tasks,
            causal_link_count: dag.causal_links().len(),
            total_cost_units,
            completion_ratio,
            top_bottlenecks: bottlenecks,
        }
    }

    /// Exports the live `DynamicTaskDag` into a Mermaid `flowchart LR` diagram highlighting
    /// critical-path tasks and causal dependencies.
    pub fn render_mermaid(dag: &DynamicTaskDag, cpm: &CriticalPathReport) -> String {
        let mut out = String::from("flowchart LR\n");
        for (id, node) in dag.nodes() {
            let is_crit = cpm
                .metrics_by_node
                .get(id)
                .is_some_and(|m| m.is_critical);
            let badge = if is_crit { " [CRIT]" } else { "" };
            let _ = writeln!(
                &mut out,
                "    {id}[\"{id}: {} ({}){badge}\"]",
                node.operator_name, node.status
            );
        }
        for (id, _) in dag.nodes() {
            for succ in dag.successors_of(id) {
                let _ = writeln!(&mut out, "    {id} --> {succ}");
            }
        }
        out
    }
}
