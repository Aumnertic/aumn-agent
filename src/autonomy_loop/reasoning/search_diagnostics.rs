use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::reasoning::beam_bfs::jaccard_similarity;
use crate::autonomy_loop::reasoning::thought_tree::{ThoughtNodeId, ThoughtStatus, ThoughtTree};

/// Per-depth search frontier profile measuring score distribution and semantic diversity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DepthFrontierProfile {
    pub depth: usize,
    pub node_count: usize,
    pub pruned_count: usize,
    pub mean_value: f64,
    pub max_value: f64,
    pub mean_pairwise_diversity: f64,
    pub shannon_prior_entropy: f64,
}

/// Comprehensive diagnostic audit of a deliberative `ThoughtTree` search episode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchDiagnosticsReport {
    pub total_nodes: usize,
    pub max_depth: usize,
    pub transposition_reuse_rate: f64,
    pub pruning_efficiency: f64,
    pub best_leaf_id: ThoughtNodeId,
    pub best_leaf_value: f64,
    pub depth_profiles: Vec<DepthFrontierProfile>,
    pub principal_variation_labels: Vec<String>,
}

/// Profiler and trace visualizer for Tree-of-Thoughts and MCTS search trees.
#[derive(Debug, Clone, Default)]
pub struct ThoughtSearchProfiler;

impl ThoughtSearchProfiler {
    /// Profiles depth-by-depth diversity, prior entropy, pruning efficiency, and principal path.
    pub fn analyze(tree: &ThoughtTree) -> SearchDiagnosticsReport {
        let stats = tree.stats();
        let mut by_depth: BTreeMap<usize, Vec<ThoughtNodeId>> = BTreeMap::new();
        let mut best_leaf_id = tree.root_id();
        let mut best_leaf_value = f64::NEG_INFINITY;

        for node in tree.nodes() {
            by_depth.entry(node.depth).or_default().push(node.id);
            let val = node.mean_value();
            let is_goal = node.status == ThoughtStatus::GoalReached;
            let best_is_goal = tree
                .get(best_leaf_id)
                .is_some_and(|n| n.status == ThoughtStatus::GoalReached);

            if (is_goal && !best_is_goal)
                || (is_goal == best_is_goal && val > best_leaf_value && node.depth > 0)
                || (best_leaf_id == tree.root_id() && val >= best_leaf_value)
            {
                best_leaf_id = node.id;
                best_leaf_value = val;
            }
        }

        let mut depth_profiles = Vec::with_capacity(by_depth.len());
        for (depth, ids) in by_depth {
            let node_count = ids.len();
            let mut pruned_count = 0usize;
            let mut sum_val = 0.0;
            let mut max_val = 0.0_f64;
            let mut token_sets = Vec::new();
            let mut priors = Vec::new();

            for &id in &ids {
                if let Some(n) = tree.get(id) {
                    if n.status == ThoughtStatus::Pruned {
                        pruned_count += 1;
                    }
                    let v = n.mean_value();
                    sum_val += v;
                    max_val = max_val.max(v);
                    priors.push(n.prior_prob().max(1e-9));
                    if let Some(prop) = &n.proposal {
                        token_sets.push(prop.token_set());
                    }
                }
            }

            let mean_value = if node_count == 0 {
                0.0
            } else {
                sum_val / (node_count as f64)
            };

            // Pairwise diversity = 1.0 - average Jaccard overlap across active siblings at `depth`.
            let mean_pairwise_diversity = if token_sets.len() <= 1 {
                1.0
            } else {
                let mut pairs = 0usize;
                let mut dist_sum = 0.0;
                for i in 0..token_sets.len() {
                    for j in (i + 1)..token_sets.len() {
                        dist_sum += 1.0 - jaccard_similarity(&token_sets[i], &token_sets[j]);
                        pairs += 1;
                    }
                }
                if pairs == 0 {
                    1.0
                } else {
                    dist_sum / (pairs as f64)
                }
            };

            let prior_sum: f64 = priors.iter().sum::<f64>().max(1e-12);
            let shannon_prior_entropy = if priors.len() <= 1 {
                0.0
            } else {
                priors
                    .iter()
                    .map(|p| {
                        let norm = *p / prior_sum;
                        -norm * norm.ln()
                    })
                    .sum::<f64>()
            };

            depth_profiles.push(DepthFrontierProfile {
                depth,
                node_count,
                pruned_count,
                mean_value,
                max_value: max_val,
                mean_pairwise_diversity,
                shannon_prior_entropy,
            });
        }

        let total_attempts = stats.total_nodes + stats.transposition_hits;
        let transposition_reuse_rate = if total_attempts == 0 {
            0.0
        } else {
            stats.transposition_hits as f64 / total_attempts as f64
        };

        let pruning_efficiency = if stats.total_nodes == 0 {
            0.0
        } else {
            stats.pruned_nodes as f64 / stats.total_nodes as f64
        };

        let principal_variation_labels = tree
            .extract_action_plan(best_leaf_id)
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.label)
            .collect();

        SearchDiagnosticsReport {
            total_nodes: stats.total_nodes,
            max_depth: stats.max_depth_reached,
            transposition_reuse_rate,
            pruning_efficiency,
            best_leaf_id,
            best_leaf_value: best_leaf_value.max(0.0),
            depth_profiles,
            principal_variation_labels,
        }
    }

    /// Formats an ASCII tree trace of top-scoring branches for debugging and audit logs.
    pub fn format_ascii_tree(tree: &ThoughtTree, max_depth: usize) -> String {
        let mut out = String::new();
        Self::render_node(tree, tree.root_id(), 0, max_depth, &mut out);
        out
    }

    fn render_node(
        tree: &ThoughtTree,
        node_id: ThoughtNodeId,
        indent: usize,
        max_depth: usize,
        out: &mut String,
    ) {
        let Some(node) = tree.get(node_id) else {
            return;
        };
        if node.depth > max_depth {
            return;
        }
        let pad = "  ".repeat(indent);
        let label = node
            .proposal
            .as_ref()
            .map_or("<root>", |p| p.label.as_str());
        let _ = writeln!(
            out,
            "{pad}[{}] {label} | V={:.3} N={} ({:?})",
            node.id,
            node.mean_value(),
            node.visit_count,
            node.status
        );
        for &child_id in &node.children {
            Self::render_node(tree, child_id, indent + 1, max_depth, out);
        }
    }
}
