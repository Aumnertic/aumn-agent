//! Breadth/Depth Curiosity Budget Allocator.
//!
//! Balances breadth exploration across top-level research facets against deep
//! follow-up drilling, single-source triangulation, and contradiction verification
//! using an Information-Gain Upper Confidence Bound (IG-UCB) policy subject to
//! query, token, iteration, and depth budgets.

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsError, KnowledgeOpsResult, jaccard_token_similarity,
    research::question_tree::{QuestionIntent, QuestionNode, QuestionNodeId, QuestionStatus, QuestionTree},
};

/// Resource caps and exploration trade-off parameters for a research session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuriosityBudgetConfig {
    /// Maximum iterative research rounds.
    pub max_iterations: usize,
    /// Total search queries permitted across the entire session.
    pub max_total_queries: usize,
    /// Maximum queries dispatched in a single iteration wave.
    pub max_queries_per_iteration: usize,
    /// Total evidence characters / token-equivalent budget ingested.
    pub max_evidence_tokens: usize,
    /// UCB1 exploration bonus coefficient `c`.
    pub ucb_exploration_c: f64,
    /// Exponential penalty per depth level (`depth_decay.powi(depth as i32)`).
    pub depth_decay: f64,
    /// Fraction of early budget reserved for breadth coverage before deep drilling (`[0.0, 1.0]`).
    pub min_breadth_coverage_before_drill: f64,
    /// Boost multiplier applied to nodes with active cross-source contradictions.
    pub contradiction_urgency_boost: f64,
    /// Boost applied when a high-importance node relies on only a single domain.
    pub single_source_triangulation_boost: f64,
    /// Maximum lexical similarity allowed between two nodes chosen in the same wave.
    pub batch_diversity_max_similarity: f64,
    /// Minimum marginal expected information gain required to keep searching.
    pub min_expected_gain_threshold: f64,
}

impl Default for CuriosityBudgetConfig {
    fn default() -> Self {
        Self {
            max_iterations: 6,
            max_total_queries: 24,
            max_queries_per_iteration: 4,
            max_evidence_tokens: 48_000,
            ucb_exploration_c: 0.42,
            depth_decay: 0.86,
            min_breadth_coverage_before_drill: 0.60,
            contradiction_urgency_boost: 0.55,
            single_source_triangulation_boost: 0.28,
            batch_diversity_max_similarity: 0.62,
            min_expected_gain_threshold: 0.08,
        }
    }
}

impl CuriosityBudgetConfig {
    pub fn validate(&self) -> KnowledgeOpsResult<()> {
        if self.max_iterations == 0 {
            return Err(KnowledgeOpsError::InvalidConfig {
                field: "max_iterations",
                reason: "must be >= 1".to_string(),
            });
        }
        if self.max_total_queries == 0 || self.max_queries_per_iteration == 0 {
            return Err(KnowledgeOpsError::InvalidConfig {
                field: "max_total_queries / max_queries_per_iteration",
                reason: "query caps must be >= 1".to_string(),
            });
        }
        if !(0.1..=1.0).contains(&self.depth_decay) {
            return Err(KnowledgeOpsError::InvalidConfig {
                field: "depth_decay",
                reason: "must lie in [0.1, 1.0]".to_string(),
            });
        }
        Ok(())
    }
}

/// Reason why the curiosity allocator prioritized a given question node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExplorationAction {
    /// First-visit breadth coverage of an unvisited depth-1 facet.
    ExpandBreadth,
    /// Follow-up drilling into an under-confident or deep child question.
    DrillDepth,
    /// Urgent adjudication of conflicting cross-source claims.
    VerifyContradiction,
    /// Independent corroboration for claims backed by only one source domain.
    TriangulateSingleSource,
    /// Session has converged or exhausted budget.
    StopConverged { reason: String },
}

/// Scored candidate decision produced by the curiosity allocator for one node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuriosityAllocationItem {
    pub node_id: QuestionNodeId,
    pub depth: usize,
    pub intent: QuestionIntent,
    pub action: ExplorationAction,
    pub utility_score: f64,
    pub expected_info_gain: f64,
    pub ucb_bonus: f64,
    pub allocated_queries: usize,
}

/// Accounting ledger tracking cumulative resource consumption and marginal gains.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BudgetLedger {
    pub iterations_completed: usize,
    pub queries_executed: usize,
    pub documents_ingested: usize,
    pub evidence_tokens_used: usize,
    pub confidence_history: Vec<f64>,
    pub completion_ratio_history: Vec<f64>,
}

impl BudgetLedger {
    pub fn remaining_queries(&self, cfg: &CuriosityBudgetConfig) -> usize {
        cfg.max_total_queries.saturating_sub(self.queries_executed)
    }

    pub fn remaining_tokens(&self, cfg: &CuriosityBudgetConfig) -> usize {
        cfg.max_evidence_tokens
            .saturating_sub(self.evidence_tokens_used)
    }

    pub fn remaining_iterations(&self, cfg: &CuriosityBudgetConfig) -> usize {
        cfg.max_iterations
            .saturating_sub(self.iterations_completed)
    }

    pub fn is_exhausted(&self, cfg: &CuriosityBudgetConfig) -> bool {
        self.remaining_iterations(cfg) == 0
            || self.remaining_queries(cfg) == 0
            || self.remaining_tokens(cfg) == 0
    }

    /// Computes marginal root confidence improvement over the most recent `window` iterations.
    pub fn recent_confidence_delta(&self, window: usize) -> Option<f64> {
        let w = window.max(1);
        if self.confidence_history.len() <= w {
            return None;
        }
        let latest = *self.confidence_history.last()?;
        let prev = self.confidence_history[self.confidence_history.len() - 1 - w];
        Some((latest - prev).max(0.0))
    }

    pub fn record_iteration(
        &mut self,
        queries_used: usize,
        docs_added: usize,
        evidence_chars: usize,
        root_confidence: f64,
        completion_ratio: f64,
    ) {
        self.iterations_completed += 1;
        self.queries_executed += queries_used;
        self.documents_ingested += docs_added;
        // Approximate 1 token ~= 4 UTF-8 bytes, minimum 1 per non-empty ingestion
        let approx_tokens = if evidence_chars == 0 {
            0
        } else {
            (evidence_chars / 4).max(1)
        };
        self.evidence_tokens_used += approx_tokens;
        self.confidence_history.push(root_confidence);
        self.completion_ratio_history.push(completion_ratio);
    }
}

/// Complete allocation plan for one iteration wave.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IterationAllocationPlan {
    pub iteration_index: usize,
    pub breadth_coverage_ratio: f64,
    pub items: Vec<CuriosityAllocationItem>,
    pub total_queries_allocated: usize,
    pub should_stop: bool,
    pub stop_reason: Option<String>,
}

/// IG-UCB Curiosity Allocator managing breadth vs. depth exploration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuriosityAllocator {
    pub config: CuriosityBudgetConfig,
    pub ledger: BudgetLedger,
}

impl CuriosityAllocator {
    pub fn new(config: CuriosityBudgetConfig) -> KnowledgeOpsResult<Self> {
        config.validate()?;
        Ok(Self {
            config,
            ledger: BudgetLedger::default(),
        })
    }

    /// Computes fraction of depth-1 breadth facets visited at least once.
    pub fn depth_one_breadth_coverage(&self, tree: &QuestionTree) -> f64 {
        let depth_one: Vec<&QuestionNode> = tree
            .ordered_nodes()
            .into_iter()
            .filter(|n| n.depth == 1 && n.status != QuestionStatus::Pruned)
            .collect();
        if depth_one.is_empty() {
            return 1.0;
        }
        let visited = depth_one.iter().filter(|n| n.visits > 0).count() as f64;
        visited / (depth_one.len() as f64)
    }

    /// Evaluates stopping criteria and allocates the optimal diversified query batch for the next round.
    pub fn plan_next_iteration(&self, tree: &QuestionTree) -> IterationAllocationPlan {
        let next_iter = self.ledger.iterations_completed + 1;
        let breadth_cov = self.depth_one_breadth_coverage(tree);

        if self.ledger.remaining_iterations(&self.config) == 0 {
            return self.stop_plan(next_iter, breadth_cov, "maximum iteration budget reached");
        }
        let rem_queries = self.ledger.remaining_queries(&self.config);
        if rem_queries == 0 {
            return self.stop_plan(next_iter, breadth_cov, "search query budget exhausted");
        }
        if self.ledger.remaining_tokens(&self.config) == 0 {
            return self.stop_plan(next_iter, breadth_cov, "evidence token budget exhausted");
        }

        let root = tree.root();
        if root.status == QuestionStatus::Answered
            && root.unresolved_contradictions == 0
            && tree.subquestion_completion_ratio() >= 0.90
        {
            return self.stop_plan(
                next_iter,
                breadth_cov,
                "root objective answered with multi-source corroboration and zero unresolved contradictions",
            );
        }

        // Diminishing returns convergence check after >= 3 rounds if no active disputes remain
        if root.unresolved_contradictions == 0
            && breadth_cov >= 0.99
            && let Some(delta) = self.ledger.recent_confidence_delta(2)
            && delta < 0.015
            && root.confidence >= tree.config.answer_confidence_threshold * 0.92
        {
            return self.stop_plan(
                next_iter,
                breadth_cov,
                "marginal confidence gain converged below 1.5% across two consecutive rounds",
            );
        }

        let candidates = tree.open_frontier_nodes();
        if candidates.is_empty() {
            return self.stop_plan(next_iter, breadth_cov, "no open frontier sub-questions remain");
        }

        let total_visits: usize = tree.ordered_nodes().iter().map(|n| n.visits).sum();
        let enforce_breadth_first = breadth_cov < self.config.min_breadth_coverage_before_drill;

        let mut scored: Vec<(CuriosityAllocationItem, String)> = candidates
            .into_iter()
            .map(|node| {
                let item = self.score_candidate_node(
                    node,
                    tree.config.answer_confidence_threshold,
                    total_visits,
                    enforce_breadth_first,
                );
                (item, node.prompt.clone())
            })
            .filter(|(item, _)| item.expected_info_gain >= self.config.min_expected_gain_threshold)
            .collect();

        if scored.is_empty() {
            return self.stop_plan(
                next_iter,
                breadth_cov,
                "all remaining frontier nodes fall below minimum expected information gain threshold",
            );
        }

        scored.sort_by(|a, b| {
            b.0.utility_score
                .partial_cmp(&a.0.utility_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let wave_budget = rem_queries.min(self.config.max_queries_per_iteration);
        let mut selected: Vec<CuriosityAllocationItem> = Vec::new();
        let mut selected_prompts: Vec<String> = Vec::new();
        let mut used_queries = 0usize;

        for (mut candidate, prompt) in scored {
            if used_queries >= wave_budget {
                break;
            }
            let too_similar = selected_prompts.iter().any(|p| {
                jaccard_token_similarity(p, &prompt) > self.config.batch_diversity_max_similarity
            });
            if too_similar && selected.len() < wave_budget {
                continue;
            }

            // Contradiction adjudication can receive 2 adversarial queries if wave budget permits
            let desired_queries = if matches!(candidate.action, ExplorationAction::VerifyContradiction)
                && (wave_budget - used_queries) >= 2
                && selected.is_empty()
            {
                2
            } else {
                1
            };
            candidate.allocated_queries = desired_queries;
            used_queries += desired_queries;
            selected_prompts.push(prompt);
            selected.push(candidate);
        }

        // Fallback if strict diversity filtered out trailing slots while high-gain candidates existed
        if selected.is_empty() {
            return self.stop_plan(next_iter, breadth_cov, "no viable diversified query candidates");
        }

        IterationAllocationPlan {
            iteration_index: next_iter,
            breadth_coverage_ratio: breadth_cov,
            items: selected,
            total_queries_allocated: used_queries,
            should_stop: false,
            stop_reason: None,
        }
    }

    fn score_candidate_node(
        &self,
        node: &QuestionNode,
        target_confidence: f64,
        total_visits: usize,
        enforce_breadth_first: bool,
    ) -> CuriosityAllocationItem {
        let depth_factor = self
            .config
            .depth_decay
            .powi((node.depth.saturating_sub(1)) as i32);

        let conf_gap = (target_confidence - node.confidence).max(0.0);
        let base_info_gain =
            (0.55 * node.epistemic_uncertainty + 0.45 * conf_gap) * node.importance_weight * depth_factor;

        let is_single_source = node.visits > 0
            && node.intent.requires_multi_source_corroboration()
            && node.corroborating_domains.len() == 1;

        let (action, action_boost) = if node.unresolved_contradictions > 0 {
            (
                ExplorationAction::VerifyContradiction,
                self.config.contradiction_urgency_boost
                    * (1.0 + 0.25 * (node.unresolved_contradictions.saturating_sub(1) as f64)),
            )
        } else if node.depth == 1 && node.visits == 0 {
            (
                ExplorationAction::ExpandBreadth,
                if enforce_breadth_first { 0.45 } else { 0.20 },
            )
        } else if is_single_source {
            (
                ExplorationAction::TriangulateSingleSource,
                self.config.single_source_triangulation_boost,
            )
        } else {
            (
                ExplorationAction::DrillDepth,
                if enforce_breadth_first && node.depth > 1 {
                    -0.25
                } else {
                    0.05
                },
            )
        };

        let expected_info_gain = (base_info_gain + action_boost.max(0.0)).max(0.0);

        // UCB1 exploration term: c * sqrt(ln(T + 2) / (n_i + 1))
        let numer = ((total_visits + 2) as f64).ln();
        let denom = (node.visits + 1) as f64;
        let ucb_bonus = self.config.ucb_exploration_c * (numer / denom).sqrt();

        // Diminishing-returns visit dampener prevents hammering an unanswerable node forever
        let visit_dampener = 1.0 / (1.0 + 0.35 * (node.visits as f64));
        let utility_score = ((expected_info_gain + ucb_bonus + action_boost) * visit_dampener).max(0.0);

        CuriosityAllocationItem {
            node_id: node.id.clone(),
            depth: node.depth,
            intent: node.intent,
            action,
            utility_score,
            expected_info_gain,
            ucb_bonus,
            allocated_queries: 0,
        }
    }

    fn stop_plan(
        &self,
        iteration_index: usize,
        breadth_coverage_ratio: f64,
        reason: &str,
    ) -> IterationAllocationPlan {
        IterationAllocationPlan {
            iteration_index,
            breadth_coverage_ratio,
            items: Vec::new(),
            total_queries_allocated: 0,
            should_stop: true,
            stop_reason: Some(reason.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::research::question_tree::{DecompositionOrigin, DecomposerConfig};

    #[test]
    fn prioritizes_breadth_before_deep_drilling_then_boosts_contradictions() {
        let mut tree = QuestionTree::decompose(
            "Compare DuckDB vs ClickHouse OLAP memory footprint and vectorized execution",
            DecomposerConfig::default(),
        )
        .expect("tree");

        let first_depth1_id = tree.open_frontier_nodes()[0].id.clone();
        let deep_child = tree
            .spawn_child(
                &first_depth1_id,
                "How does DuckDB out-of-core hash aggregation spill temporary partitions to NVMe?",
                QuestionIntent::Implementation,
                DecompositionOrigin::DepthFollowUp {
                    trigger_claim_id: "c-spill".into(),
                },
                0.95,
            )
            .expect("spawn")
            .expect("deep child id");

        let mut allocator = CuriosityAllocator::new(CuriosityBudgetConfig {
            max_queries_per_iteration: 3,
            ..CuriosityBudgetConfig::default()
        })
        .expect("allocator");

        // Round 1: Breadth coverage is 0%, so all selected items should be ExpandBreadth (depth 1)
        let plan1 = allocator.plan_next_iteration(&tree);
        assert!(!plan1.should_stop);
        assert!(
            plan1
                .items
                .iter()
                .all(|it| it.action == ExplorationAction::ExpandBreadth && it.depth == 1)
        );

        // Mark all depth-1 nodes visited, and mark deep_child as having an unresolved contradiction
        let depth1_ids: Vec<String> = tree
            .ordered_nodes()
            .into_iter()
            .filter(|n| n.depth == 1)
            .map(|n| n.id.clone())
            .collect();
        for id in &depth1_ids {
            tree.record_node_evidence(id, &["c1".into()], &["vldb.org".into()], 0.65, 0)
                .expect("update");
        }
        tree.record_node_evidence(&deep_child, &["c2".into()], &["duckdb.org".into()], 0.50, 2)
            .expect("conflict update");
        allocator.ledger.record_iteration(3, 4, 8000, tree.root().confidence, 0.2);

        let plan2 = allocator.plan_next_iteration(&tree);
        assert!(!plan2.should_stop);
        assert_eq!(plan2.items[0].node_id, deep_child);
        assert_eq!(plan2.items[0].action, ExplorationAction::VerifyContradiction);
    }
}
