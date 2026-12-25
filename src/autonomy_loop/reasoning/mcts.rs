use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::AcceptanceSuite;
use crate::autonomy_loop::htn::domain::HtnDomain;
use crate::autonomy_loop::htn::world_state::WorldState;
use crate::autonomy_loop::reasoning::evaluators::HeuristicValueEvaluator;
use crate::autonomy_loop::reasoning::puct_policy::{PuctPolicy, SelectionPolicyConfig};
use crate::autonomy_loop::reasoning::rollout_policy::DomainRolloutSimulator;
use crate::autonomy_loop::reasoning::thought_tree::{
    ReasoningActionProposal, ThoughtNodeId, ThoughtStatus, ThoughtTree,
};
use crate::autonomy_loop::AutonomyResult;

/// Value backpropagation rule updating ancestor nodes from leaf playout returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MctsBackpropMode {
    /// Undiscounted Monte Carlo return propagated equally to every ancestor.
    UndiscountedMean,
    /// Step-discounted backup `G_{t-1} = gamma * G_t` discouraging unnecessarily long plans.
    DiscountedReturn,
}

/// Configuration for the MCTS (UCT/PUCT) deliberative search engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MctsConfig {
    pub iterations: usize,
    pub parallel_batch_size: usize,
    pub max_tree_depth: usize,
    pub rollout_horizon: usize,
    pub discount_gamma: f64,
    pub backprop_mode: MctsBackpropMode,
    pub policy_temperature: f64,
    pub early_stop_on_confirmed_goal_visits: u64,
    pub selection: SelectionPolicyConfig,
}

impl Default for MctsConfig {
    fn default() -> Self {
        Self {
            iterations: 64,
            parallel_batch_size: 4,
            max_tree_depth: 10,
            rollout_horizon: 4,
            discount_gamma: 0.97,
            backprop_mode: MctsBackpropMode::DiscountedReturn,
            policy_temperature: 0.75,
            early_stop_on_confirmed_goal_visits: 6,
            selection: SelectionPolicyConfig::default(),
        }
    }
}

/// Empirical visit and value distribution entry for a root child action after MCTS search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MctsActionVisit {
    pub child_id: ThoughtNodeId,
    pub action_label: String,
    pub visits: u64,
    pub mean_q_value: f64,
    pub max_q_value: f64,
    pub empirical_policy_prob: f64,
}

/// Comprehensive search result returned by `MctsEngine::search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MctsSearchResult {
    pub iterations_completed: usize,
    pub root_visits: u64,
    pub goal_found: bool,
    pub best_goal_or_leaf_id: ThoughtNodeId,
    pub root_best_action: Option<ReasoningActionProposal>,
    pub principal_variation: Vec<ReasoningActionProposal>,
    pub root_policy: Vec<MctsActionVisit>,
}

/// Monte Carlo Tree Search engine with UCT/PUCT selection, progressive widening,
/// virtual-loss batched rollouts, and discounted value backpropagation.
#[derive(Debug, Clone)]
pub struct MctsEngine {
    pub config: MctsConfig,
    policy: PuctPolicy,
}

impl Default for MctsEngine {
    fn default() -> Self {
        Self::new(MctsConfig::default())
    }
}

impl MctsEngine {
    pub fn new(config: MctsConfig) -> Self {
        let policy = PuctPolicy::new(config.selection.clone());
        Self { config, policy }
    }

    /// Runs MCTS starting from `initial_state` and returns both the populated `ThoughtTree`
    /// and the extracted `MctsSearchResult` (principal variation + root visit distribution).
    pub fn search(
        &self,
        domain: &HtnDomain,
        goal_suite: &AcceptanceSuite,
        evaluator: &HeuristicValueEvaluator,
        simulator: &DomainRolloutSimulator,
        initial_state: WorldState,
    ) -> AutonomyResult<(ThoughtTree, MctsSearchResult)> {
        let root_card =
            evaluator.evaluate_state(domain, goal_suite, &initial_state, None, 0.0)?;
        let mut tree = ThoughtTree::new(initial_state, root_card.composite_value);
        let root_id = tree.root_id();

        if root_card.is_terminal_goal {
            if let Some(r_mut) = tree.get_mut(root_id) {
                r_mut.status = ThoughtStatus::GoalReached;
                r_mut.visit_count = 1;
                r_mut.total_value = root_card.composite_value;
            }
            return Ok((
                tree,
                MctsSearchResult {
                    iterations_completed: 0,
                    root_visits: 1,
                    goal_found: true,
                    best_goal_or_leaf_id: root_id,
                    root_best_action: None,
                    principal_variation: Vec::new(),
                    root_policy: Vec::new(),
                },
            ));
        }

        let batch_size = self.config.parallel_batch_size.max(1);
        let mut iterations_done = 0usize;
        let mut best_goal_node: Option<ThoughtNodeId> = None;

        while iterations_done < self.config.iterations {
            let current_batch = (self.config.iterations - iterations_done).min(batch_size);
            let mut batch_trajectories: Vec<(Vec<ThoughtNodeId>, f64, bool)> =
                Vec::with_capacity(current_batch);

            // Phase 1 & 2 (Batched): Selection + Virtual Loss + Progressive Expansion + Rollout Evaluation
            for _ in 0..current_batch {
                let path = self.select_and_expand(
                    domain,
                    goal_suite,
                    evaluator,
                    simulator,
                    &mut tree,
                )?;
                self.policy.apply_virtual_loss(&mut tree, &path);

                let leaf_id = *path.last().unwrap_or(&root_id);
                let (leaf_value, is_goal) =
                    self.evaluate_or_rollout(domain, goal_suite, evaluator, simulator, &tree, leaf_id)?;

                if is_goal {
                    if let Some(leaf_mut) = tree.get_mut(leaf_id) {
                        leaf_mut.status = ThoughtStatus::GoalReached;
                    }
                    best_goal_node = match best_goal_node {
                        None => Some(leaf_id),
                        Some(prev) => {
                            let prev_depth = tree.get(prev).map_or(usize::MAX, |n| n.depth);
                            let cur_depth = tree.get(leaf_id).map_or(usize::MAX, |n| n.depth);
                            if cur_depth < prev_depth {
                                Some(leaf_id)
                            } else {
                                Some(prev)
                            }
                        }
                    };
                }

                batch_trajectories.push((path, leaf_value, is_goal));
                iterations_done += 1;
            }

            // Phase 4: Release virtual loss and backpropagate returns along all batch trajectories.
            for (path, leaf_value, _) in batch_trajectories {
                self.policy.clear_virtual_loss(&mut tree, &path);
                self.backpropagate(&mut tree, &path, leaf_value);
            }

            // Early stopping once a confirmed goal branch accumulates sufficient visit confidence.
            if let Some(goal_nid) = best_goal_node
                && self.config.early_stop_on_confirmed_goal_visits > 0
                && tree
                    .get(goal_nid)
                    .is_some_and(|n| n.visit_count >= self.config.early_stop_on_confirmed_goal_visits)
            {
                break;
            }
        }

        let result = self.summarize_search(&tree, iterations_done, best_goal_node)?;
        Ok((tree, result))
    }

    fn select_and_expand(
        &self,
        domain: &HtnDomain,
        goal_suite: &AcceptanceSuite,
        evaluator: &HeuristicValueEvaluator,
        simulator: &DomainRolloutSimulator,
        tree: &mut ThoughtTree,
    ) -> AutonomyResult<Vec<ThoughtNodeId>> {
        let mut path = vec![tree.root_id()];
        let mut current_id = tree.root_id();

        loop {
            let Some(cur_node) = tree.get(current_id).cloned() else {
                break;
            };
            if matches!(
                cur_node.status,
                ThoughtStatus::GoalReached | ThoughtStatus::DeadEnd | ThoughtStatus::Pruned
            ) || cur_node.depth >= self.config.max_tree_depth
            {
                break;
            }

            // Ensure all valid children of `current_id` are materialized when first visited or widened.
            if cur_node.children.is_empty() {
                let expanded = self.expand_all_children(
                    domain,
                    goal_suite,
                    evaluator,
                    simulator,
                    tree,
                    current_id,
                )?;
                if expanded.is_empty() {
                    if let Some(n_mut) = tree.get_mut(current_id) {
                        n_mut.status = ThoughtStatus::DeadEnd;
                    }
                    break;
                }
                // Return the highest-prior newly expanded child on first expansion!
                path.push(expanded[0]);
                break;
            }

            let total_children = cur_node.children.len();
            let active_window = self
                .policy
                .allowed_children_count(cur_node.visit_count, total_children);
            let active_slice = &cur_node.children[..active_window];

            // If progressive widening just unlocked an unvisited child, pick it immediately.
            if let Some(&unvisited_id) = active_slice.iter().find(|&&cid| {
                tree.get(cid).is_some_and(|c| {
                    c.visit_count == 0
                        && c.virtual_loss <= 1e-9
                        && c.status != ThoughtStatus::Pruned
                })
            }) {
                path.push(unvisited_id);
                break;
            }

            // Score active children using UCT / PUCT.
            let is_root = current_id == tree.root_id();
            let mut best_child: Option<(ThoughtNodeId, f64)> = None;
            for (rank_idx, &cid) in active_slice.iter().enumerate() {
                let Some(child) = tree.get(cid) else {
                    continue;
                };
                if child.status == ThoughtStatus::Pruned {
                    continue;
                }
                let score = self.policy.score_child(
                    cur_node.visit_count,
                    child,
                    rank_idx,
                    active_slice.len(),
                    is_root,
                );
                if best_child.is_none_or(|(_, best_s)| score > best_s) {
                    best_child = Some((cid, score));
                }
            }

            let Some((next_id, _)) = best_child else {
                break;
            };
            path.push(next_id);
            current_id = next_id;
        }

        Ok(path)
    }

    fn expand_all_children(
        &self,
        domain: &HtnDomain,
        goal_suite: &AcceptanceSuite,
        evaluator: &HeuristicValueEvaluator,
        simulator: &DomainRolloutSimulator,
        tree: &mut ThoughtTree,
        parent_id: ThoughtNodeId,
    ) -> AutonomyResult<Vec<ThoughtNodeId>> {
        let Some(parent_state) = tree.get(parent_id).map(|n| n.state_snapshot.clone()) else {
            return Ok(Vec::new());
        };
        let cumulative_cost = self.cumulative_cost(tree, parent_id);
        let proposals = simulator.propose_applicable_actions(domain, &parent_state)?;

        let mut added = Vec::new();
        for proposal in proposals {
            let Some(next_state) =
                simulator.simulate_single_step(domain, &parent_state, &proposal)?
            else {
                continue;
            };
            let card = evaluator.evaluate_state(
                domain,
                goal_suite,
                &next_state,
                Some(&proposal),
                cumulative_cost,
            )?;
            // In MCTS tree search, keep distinct branches (`deduplicate_states = false`) so transpositions
            // at shallower depths don't starve exploration of alternate action sequences.
            if let Some(cid) = tree.add_child(
                parent_id,
                proposal,
                next_state,
                card.composite_value,
                card.epistemic_uncertainty,
                false,
            )? {
                if card.is_terminal_goal
                    && let Some(c_mut) = tree.get_mut(cid)
                {
                    c_mut.status = ThoughtStatus::GoalReached;
                }
                added.push(cid);
            }
        }
        Ok(added)
    }

    fn evaluate_or_rollout(
        &self,
        domain: &HtnDomain,
        goal_suite: &AcceptanceSuite,
        evaluator: &HeuristicValueEvaluator,
        simulator: &DomainRolloutSimulator,
        tree: &ThoughtTree,
        leaf_id: ThoughtNodeId,
    ) -> AutonomyResult<(f64, bool)> {
        let Some(leaf) = tree.get(leaf_id) else {
            return Ok((0.0, false));
        };
        if leaf.status == ThoughtStatus::GoalReached {
            return Ok((leaf.heuristic_value.max(0.98), true));
        }
        if leaf.status == ThoughtStatus::DeadEnd {
            return Ok((leaf.heuristic_value * 0.4, false));
        }
        let outcome = simulator.greedy_rollout(
            domain,
            goal_suite,
            evaluator,
            &leaf.state_snapshot,
            self.config.rollout_horizon,
        )?;
        let blended = (0.40 * leaf.heuristic_value + 0.60 * outcome.discounted_return).clamp(0.0, 1.0);
        Ok((blended, outcome.reached_goal && outcome.steps.is_empty()))
    }

    fn backpropagate(&self, tree: &mut ThoughtTree, path: &[ThoughtNodeId], leaf_value: f64) {
        let mut running = leaf_value.clamp(0.0, 1.0);
        for (steps_from_leaf, &nid) in path.iter().rev().enumerate() {
            if steps_from_leaf > 0 && self.config.backprop_mode == MctsBackpropMode::DiscountedReturn
            {
                running *= self.config.discount_gamma;
            }
            if let Some(node) = tree.get_mut(nid) {
                node.visit_count += 1;
                node.total_value += running;
                if running > node.max_value {
                    node.max_value = running;
                }
            }
        }
    }

    fn summarize_search(
        &self,
        tree: &ThoughtTree,
        iterations_completed: usize,
        best_goal_node: Option<ThoughtNodeId>,
    ) -> AutonomyResult<MctsSearchResult> {
        let root_id = tree.root_id();
        let root_node = tree.get(root_id);
        let root_visits = root_node.map_or(0, |r| r.visit_count);
        let root_children = root_node
            .map(|r| r.children.clone())
            .unwrap_or_default();

        let tau = self.config.policy_temperature.max(0.05);
        let inv_tau = 1.0 / tau;

        let raw_weights: Vec<(ThoughtNodeId, f64)> = root_children
            .iter()
            .filter_map(|&cid| {
                let c = tree.get(cid)?;
                let w = if c.visit_count == 0 {
                    0.0
                } else {
                    (c.visit_count as f64).powf(inv_tau)
                };
                Some((cid, w))
            })
            .collect();
        let weight_sum: f64 = raw_weights.iter().map(|(_, w)| *w).sum::<f64>().max(1e-12);

        let mut root_policy = Vec::with_capacity(raw_weights.len());
        for (cid, w) in raw_weights {
            if let Some(c) = tree.get(cid) {
                let label = c
                    .proposal
                    .as_ref()
                    .map_or_else(|| cid.to_string(), |p| p.label.clone());
                root_policy.push(MctsActionVisit {
                    child_id: cid,
                    action_label: label,
                    visits: c.visit_count,
                    mean_q_value: c.mean_value(),
                    max_q_value: c.max_value,
                    empirical_policy_prob: if weight_sum <= 1e-11 {
                        0.0
                    } else {
                        w / weight_sum
                    },
                });
            }
        }
        root_policy.sort_by(|a, b| {
            b.visits
                .cmp(&a.visits)
                .then_with(|| {
                    b.mean_q_value
                        .partial_cmp(&a.mean_q_value)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.action_label.cmp(&b.action_label))
        });

        let root_best_action = root_policy
            .first()
            .and_then(|entry| tree.get(entry.child_id))
            .and_then(|n| n.proposal.clone());

        let (best_target_id, principal_variation) = if let Some(goal_id) = best_goal_node {
            (goal_id, tree.extract_action_plan(goal_id)?)
        } else {
            let pv_leaf = self.follow_greedy_pv(tree, root_id);
            (pv_leaf, tree.extract_action_plan(pv_leaf)?)
        };

        Ok(MctsSearchResult {
            iterations_completed,
            root_visits,
            goal_found: best_goal_node.is_some(),
            best_goal_or_leaf_id: best_target_id,
            root_best_action,
            principal_variation,
            root_policy,
        })
    }

    fn follow_greedy_pv(&self, tree: &ThoughtTree, start: ThoughtNodeId) -> ThoughtNodeId {
        let mut cursor = start;
        while let Some(node) = tree.get(cursor) {
            let next = node
                .children
                .iter()
                .filter_map(|&cid| tree.get(cid))
                .filter(|c| c.visit_count > 0)
                .max_by(|a, b| {
                    a.visit_count.cmp(&b.visit_count).then_with(|| {
                        a.mean_value()
                            .partial_cmp(&b.mean_value())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                });
            match next {
                Some(best_child) => cursor = best_child.id,
                None => break,
            }
        }
        cursor
    }

    fn cumulative_cost(&self, tree: &ThoughtTree, node_id: ThoughtNodeId) -> f64 {
        let Ok(path) = tree.lineage_path(node_id) else {
            return 0.0;
        };
        path.into_iter()
            .filter_map(|id| tree.get(id).and_then(|n| n.proposal.as_ref()))
            .map(|p| p.estimated_cost)
            .sum()
    }
}
