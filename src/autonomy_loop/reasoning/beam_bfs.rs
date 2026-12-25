use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::AcceptanceSuite;
use crate::autonomy_loop::htn::domain::HtnDomain;
use crate::autonomy_loop::htn::world_state::WorldState;
use crate::autonomy_loop::reasoning::evaluators::HeuristicValueEvaluator;
use crate::autonomy_loop::reasoning::rollout_policy::DomainRolloutSimulator;
use crate::autonomy_loop::reasoning::thought_tree::{
    ReasoningActionProposal, ThoughtNodeId, ThoughtStatus, ThoughtTree,
};
use crate::autonomy_loop::AutonomyResult;

/// Search strategy variant executed by `TreeOfThoughtsExplorer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToTSearchMode {
    /// Standard level-by-level Breadth-First Search up to `max_depth` and `max_expansions`.
    BreadthFirst,
    /// Diversity-penalized Top-K Beam Search keeping the `beam_width` most promising diverse frontiers per level.
    DiversityBeam,
}

/// Configuration parameters controlling Tree-of-Thoughts Beam/BFS search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BeamSearchConfig {
    pub mode: ToTSearchMode,
    pub beam_width: usize,
    pub max_depth: usize,
    pub max_branching_per_node: usize,
    pub max_total_nodes: usize,
    pub min_prune_threshold: f64,
    pub goal_stop_threshold: f64,
    /// Weight `[0.0, 1.0]` penalizing Jaccard token overlap with already-selected beam siblings.
    pub diversity_penalty_weight: f64,
    pub lookahead_rollout_steps: usize,
    pub deduplicate_transpositions: bool,
}

impl Default for BeamSearchConfig {
    fn default() -> Self {
        Self {
            mode: ToTSearchMode::DiversityBeam,
            beam_width: 4,
            max_depth: 8,
            max_branching_per_node: 6,
            max_total_nodes: 512,
            min_prune_threshold: 0.15,
            goal_stop_threshold: 0.95,
            diversity_penalty_weight: 0.18,
            lookahead_rollout_steps: 2,
            deduplicate_transpositions: true,
        }
    }
}

/// Candidate child expansion generated during a single ToT level expansion.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateExpansion {
    pub node_id: ThoughtNodeId,
    pub base_score: f64,
    pub lookahead_blended_score: f64,
    pub tokens: BTreeSet<String>,
    pub reached_goal: bool,
}

/// Result returned when `TreeOfThoughtsExplorer` completes exploration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToTSearchResult {
    pub best_node_id: ThoughtNodeId,
    pub best_value: f64,
    pub goal_satisfied: bool,
    pub winning_plan: Vec<ReasoningActionProposal>,
    pub levels_explored: usize,
    pub nodes_created: usize,
}

/// Tree-of-Thoughts (ToT) Breadth-First & Diversity-Beam reasoning explorer.
#[derive(Debug, Clone)]
pub struct TreeOfThoughtsExplorer {
    pub config: BeamSearchConfig,
}

impl Default for TreeOfThoughtsExplorer {
    fn default() -> Self {
        Self::new(BeamSearchConfig::default())
    }
}

impl TreeOfThoughtsExplorer {
    pub fn new(config: BeamSearchConfig) -> Self {
        Self { config }
    }

    /// Explores a `ThoughtTree` starting from `initial_state`, expanding candidate actions from `simulator`,
    /// scoring via `evaluator` + bounded lookahead rollouts, and selecting diverse beams at each depth.
    pub fn search(
        &self,
        domain: &HtnDomain,
        goal_suite: &AcceptanceSuite,
        evaluator: &HeuristicValueEvaluator,
        simulator: &DomainRolloutSimulator,
        initial_state: WorldState,
    ) -> AutonomyResult<(ThoughtTree, ToTSearchResult)> {
        let root_card =
            evaluator.evaluate_state(domain, goal_suite, &initial_state, None, 0.0)?;
        let mut tree = ThoughtTree::new(initial_state, root_card.composite_value);
        let root_id = tree.root_id();

        if root_card.is_terminal_goal {
            if let Some(root_mut) = tree.get_mut(root_id) {
                root_mut.status = ThoughtStatus::GoalReached;
            }
            return Ok((
                tree,
                ToTSearchResult {
                    best_node_id: root_id,
                    best_value: root_card.composite_value,
                    goal_satisfied: true,
                    winning_plan: Vec::new(),
                    levels_explored: 0,
                    nodes_created: 1,
                },
            ));
        }

        let mut frontier = vec![root_id];
        let mut best_node_id = root_id;
        let mut best_value = root_card.composite_value;
        let mut goal_satisfied = false;
        let mut levels_explored = 0usize;

        for depth in 0..self.config.max_depth {
            if frontier.is_empty() || tree.len() >= self.config.max_total_nodes {
                break;
            }
            levels_explored = depth + 1;
            let mut level_candidates: Vec<CandidateExpansion> = Vec::new();

            for &parent_id in &frontier {
                if tree.len() >= self.config.max_total_nodes {
                    break;
                }
                let Some(parent_state) = tree.get(parent_id).map(|n| n.state_snapshot.clone())
                else {
                    continue;
                };
                let cumulative_cost = self.cumulative_cost(&tree, parent_id);

                let mut proposals = simulator.propose_applicable_actions(domain, &parent_state)?;
                proposals.truncate(self.config.max_branching_per_node);

                if proposals.is_empty() {
                    if let Some(p_mut) = tree.get_mut(parent_id)
                        && p_mut.status == ThoughtStatus::Open
                    {
                        p_mut.status = ThoughtStatus::DeadEnd;
                    }
                    continue;
                }

                for proposal in proposals {
                    if tree.len() >= self.config.max_total_nodes {
                        break;
                    }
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

                    if card.composite_value < self.config.min_prune_threshold
                        && !card.is_terminal_goal
                    {
                        continue;
                    }

                    // Optional bounded lookahead rollout to sharpen greedy horizon estimate.
                    let lookahead_score = if !card.is_terminal_goal
                        && self.config.lookahead_rollout_steps > 0
                    {
                        let outcome = simulator.greedy_rollout(
                            domain,
                            goal_suite,
                            evaluator,
                            &next_state,
                            self.config.lookahead_rollout_steps,
                        )?;
                        0.65 * card.composite_value + 0.35 * outcome.terminal_value
                    } else {
                        card.composite_value
                    };

                    let tokens = proposal.token_set();
                    let Some(child_id) = tree.add_child(
                        parent_id,
                        proposal,
                        next_state,
                        lookahead_score,
                        card.epistemic_uncertainty,
                        self.config.deduplicate_transpositions,
                    )?
                    else {
                        continue;
                    };

                    if card.is_terminal_goal
                        || lookahead_score >= self.config.goal_stop_threshold
                    {
                        if card.is_terminal_goal
                            && let Some(c_mut) = tree.get_mut(child_id)
                        {
                            c_mut.status = ThoughtStatus::GoalReached;
                        }
                        if card.is_terminal_goal {
                            goal_satisfied = true;
                        }
                    }

                    if lookahead_score > best_value || (card.is_terminal_goal && !goal_satisfied) {
                        best_value = lookahead_score;
                        best_node_id = child_id;
                    }
                    if card.is_terminal_goal
                        && (tree
                            .get(best_node_id)
                            .is_none_or(|n| n.status != ThoughtStatus::GoalReached)
                            || lookahead_score >= best_value)
                    {
                        best_value = lookahead_score;
                        best_node_id = child_id;
                    }

                    level_candidates.push(CandidateExpansion {
                        node_id: child_id,
                        base_score: card.composite_value,
                        lookahead_blended_score: lookahead_score,
                        tokens,
                        reached_goal: card.is_terminal_goal,
                    });
                }
            }

            if goal_satisfied {
                break;
            }

            frontier = match self.config.mode {
                ToTSearchMode::BreadthFirst => level_candidates
                    .into_iter()
                    .map(|c| c.node_id)
                    .collect(),
                ToTSearchMode::DiversityBeam => self.select_diverse_beam(&mut tree, level_candidates),
            };
        }

        let winning_plan = tree.extract_action_plan(best_node_id)?;
        let nodes_created = tree.len();
        Ok((
            tree,
            ToTSearchResult {
                best_node_id,
                best_value,
                goal_satisfied,
                winning_plan,
                levels_explored,
                nodes_created,
            },
        ))
    }

    /// Selects up to `beam_width` candidates via Maximal Marginal Relevance (MMR)-style greedy selection:
    /// `adjusted = score - diversity_penalty_weight * max_jaccard_similarity(cand, already_chosen)`.
    fn select_diverse_beam(
        &self,
        tree: &mut ThoughtTree,
        mut candidates: Vec<CandidateExpansion>,
    ) -> Vec<ThoughtNodeId> {
        let mut selected: Vec<CandidateExpansion> = Vec::new();
        let target_k = self.config.beam_width.max(1);

        while selected.len() < target_k && !candidates.is_empty() {
            let mut best_idx = 0usize;
            let mut best_mmr = f64::NEG_INFINITY;

            for (idx, cand) in candidates.iter().enumerate() {
                let max_sim = selected
                    .iter()
                    .map(|chosen| jaccard_similarity(&cand.tokens, &chosen.tokens))
                    .fold(0.0_f64, f64::max);
                let mmr =
                    cand.lookahead_blended_score - self.config.diversity_penalty_weight * max_sim;
                if mmr > best_mmr {
                    best_mmr = mmr;
                    best_idx = idx;
                }
            }
            selected.push(candidates.remove(best_idx));
        }

        // Prune unselected candidates at this beam level so tree stats remain accurate.
        for dropped in candidates {
            tree.prune_subtree(dropped.node_id);
        }

        selected.into_iter().map(|c| c.node_id).collect()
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

pub fn jaccard_similarity(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let inter = a.intersection(b).count();
    let union = a.union(b).count();
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}
