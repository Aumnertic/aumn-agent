use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::world_state::StateDiff;
use crate::autonomy_loop::reasoning::reflexion::{ReflexionLesson, ReflexionMemory};
use crate::autonomy_loop::reasoning::thought_tree::{ThoughtNodeId, ThoughtStatus, ThoughtTree};
use crate::autonomy_loop::AutonomyResult;

/// Temporal-difference step credit/blame attribution along a `ThoughtTree` branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepAttribution {
    pub parent_id: ThoughtNodeId,
    pub child_id: ThoughtNodeId,
    pub depth: usize,
    pub action_label: String,
    pub parent_value: f64,
    pub child_value: f64,
    /// `advantage = child_value - parent_value` (negative indicates value drop / blame step).
    pub td_advantage: f64,
}

/// Counterfactual comparison between a failed/low-value branch and a succeeding sibling trajectory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DivergenceAnalysis {
    pub failed_leaf_id: ThoughtNodeId,
    pub winning_leaf_id: ThoughtNodeId,
    pub lowest_common_ancestor: ThoughtNodeId,
    pub failed_first_step: Option<String>,
    pub winning_first_step: Option<String>,
    pub culprit_step: Option<StepAttribution>,
    pub failed_branch_attributions: Vec<StepAttribution>,
    pub winning_branch_attributions: Vec<StepAttribution>,
    pub terminal_state_diff: StateDiff,
    pub counterfactual_regret: f64,
}

/// Analyzes failed vs successful `ThoughtTree` rollouts to assign step-level blame and synthesize
/// actionable `ReflexionLesson` constraints.
#[derive(Debug, Clone, Default)]
pub struct CounterfactualAnalyzer;

impl CounterfactualAnalyzer {
    /// Computes Temporal-Difference step attributions `A_t = V(s_{t+1}) - V(s_t)` along root-to-`leaf_id`.
    pub fn attribute_trajectory(
        tree: &ThoughtTree,
        leaf_id: ThoughtNodeId,
    ) -> AutonomyResult<Vec<StepAttribution>> {
        let path = tree.lineage_path(leaf_id)?;
        let mut attributions = Vec::with_capacity(path.len().saturating_sub(1));

        for pair in path.windows(2) {
            let p_id = pair[0];
            let c_id = pair[1];
            let Some(p_node) = tree.get(p_id) else {
                continue;
            };
            let Some(c_node) = tree.get(c_id) else {
                continue;
            };
            let label = c_node
                .proposal
                .as_ref()
                .map_or_else(|| c_id.to_string(), |p| p.label.clone());
            let p_val = p_node.mean_value();
            let c_val = c_node.mean_value();

            attributions.push(StepAttribution {
                parent_id: p_id,
                child_id: c_id,
                depth: c_node.depth,
                action_label: label,
                parent_value: p_val,
                child_value: c_val,
                td_advantage: c_val - p_val,
            });
        }
        Ok(attributions)
    }

    /// Compares `failed_leaf_id` against `winning_leaf_id`, locating their Lowest Common Ancestor (LCA),
    /// sharpest negative-advantage culprit step, and terminal `StateDiff`.
    pub fn compare_branches(
        tree: &ThoughtTree,
        failed_leaf_id: ThoughtNodeId,
        winning_leaf_id: ThoughtNodeId,
    ) -> AutonomyResult<DivergenceAnalysis> {
        let failed_path = tree.lineage_path(failed_leaf_id)?;
        let winning_path = tree.lineage_path(winning_leaf_id)?;

        let mut lca = tree.root_id();
        let mut diverge_idx = 0usize;
        for (idx, (&f_id, &w_id)) in failed_path.iter().zip(winning_path.iter()).enumerate() {
            if f_id == w_id {
                lca = f_id;
                diverge_idx = idx + 1;
            } else {
                break;
            }
        }

        let failed_first_step = failed_path
            .get(diverge_idx)
            .and_then(|&id| tree.get(id))
            .and_then(|n| n.proposal.as_ref())
            .map(|p| p.label.clone());

        let winning_first_step = winning_path
            .get(diverge_idx)
            .and_then(|&id| tree.get(id))
            .and_then(|n| n.proposal.as_ref())
            .map(|p| p.label.clone());

        let failed_attrs = Self::attribute_trajectory(tree, failed_leaf_id)?;
        let winning_attrs = Self::attribute_trajectory(tree, winning_leaf_id)?;

        let lca_depth = tree.get(lca).map_or(0, |n| n.depth);
        let culprit_step = failed_attrs
            .iter()
            .filter(|a| a.depth > lca_depth)
            .min_by(|a, b| {
                a.td_advantage
                    .partial_cmp(&b.td_advantage)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .cloned();

        let failed_state = tree
            .get(failed_leaf_id)
            .map(|n| &n.state_snapshot)
            .expect("validated via lineage_path");
        let winning_state = tree
            .get(winning_leaf_id)
            .map(|n| &n.state_snapshot)
            .expect("validated via lineage_path");
        let terminal_state_diff = failed_state.diff_to(winning_state);

        let f_val = tree.get(failed_leaf_id).map_or(0.0, |n| n.mean_value());
        let w_val = tree.get(winning_leaf_id).map_or(0.0, |n| n.mean_value());
        let counterfactual_regret = (w_val - f_val).max(0.0);

        Ok(DivergenceAnalysis {
            failed_leaf_id,
            winning_leaf_id,
            lowest_common_ancestor: lca,
            failed_first_step,
            winning_first_step,
            culprit_step,
            failed_branch_attributions: failed_attrs,
            winning_branch_attributions: winning_attrs,
            terminal_state_diff,
            counterfactual_regret,
        })
    }

    /// Scans `tree` for dead-end or low-value leaves paired with a high-value or goal-reaching leaf,
    /// performs counterfactual analysis, and distills a `ReflexionLesson` into `memory`.
    pub fn distill_counterfactual_lessons(
        tree: &ThoughtTree,
        memory: &mut ReflexionMemory,
        task_context: &str,
        min_regret_threshold: f64,
        now_ms: u64,
    ) -> AutonomyResult<Vec<ReflexionLesson>> {
        let best_winner = tree
            .nodes()
            .iter()
            .filter(|n| n.depth > 0)
            .max_by(|a, b| {
                let ag = a.status == ThoughtStatus::GoalReached;
                let bg = b.status == ThoughtStatus::GoalReached;
                ag.cmp(&bg).then_with(|| {
                    a.mean_value()
                        .partial_cmp(&b.mean_value())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            })
            .map(|n| n.id);

        let Some(winner_id) = best_winner else {
            return Ok(Vec::new());
        };

        let dead_ends: Vec<ThoughtNodeId> = tree
            .nodes()
            .iter()
            .filter(|n| {
                n.id != winner_id
                    && n.depth > 0
                    && (n.status == ThoughtStatus::DeadEnd || n.mean_value() < 0.30)
            })
            .map(|n| n.id)
            .collect();

        let mut created = Vec::new();
        for failed_id in dead_ends {
            let analysis = Self::compare_branches(tree, failed_id, winner_id)?;
            if analysis.counterfactual_regret < min_regret_threshold {
                continue;
            }
            let bad_step = analysis
                .failed_first_step
                .clone()
                .or_else(|| analysis.culprit_step.as_ref().map(|c| c.action_label.clone()))
                .unwrap_or_else(|| "unknown_step".to_string());
            let good_step = analysis
                .winning_first_step
                .clone()
                .unwrap_or_else(|| "alternate_verified_branch".to_string());

            let synthetic_diag = format!(
                "contract dead-end after choosing `{bad_step}` at LCA {} (regret {:.3})",
                analysis.lowest_common_ancestor, analysis.counterfactual_regret
            );
            let missing_keys: Vec<String> = analysis
                .terminal_state_diff
                .added
                .keys()
                .take(3)
                .map(ToString::to_string)
                .collect();
            let root_cause = if missing_keys.is_empty() {
                format!("branch `{bad_step}` stalled before establishing goal preconditions")
            } else {
                format!(
                    "branch `{bad_step}` failed to establish required fluents [{}]",
                    missing_keys.join(", ")
                )
            };
            let directive = format!(
                "At divergence point {}, prefer `{good_step}` instead of `{bad_step}`",
                analysis.lowest_common_ancestor
            );
            let avoided_tag = tree
                .get(failed_id)
                .and_then(|n| n.proposal.as_ref())
                .and_then(|p| p.tags.first().cloned());

            let lid = memory.record_failure_reflection(
                &synthetic_diag,
                &bad_step,
                task_context,
                root_cause,
                directive,
                avoided_tag,
                None,
                now_ms,
            );
            if let Some(lesson) = memory.get_lesson(&lid).cloned() {
                created.push(lesson);
            }
        }
        Ok(created)
    }
}
