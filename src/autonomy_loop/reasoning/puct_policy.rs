use serde::{Deserialize, Serialize};

use crate::autonomy_loop::reasoning::thought_tree::{ThoughtNode, ThoughtNodeId, ThoughtTree};

/// Bandit selection formula governing MCTS tree traversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MctsSelectionRule {
    /// Classical Upper Confidence Bound for Trees: `Q(s,a) + c * sqrt(ln(N(s)) / n(s,a))`.
    Uct,
    /// AlphaZero-style Predictor + UCT: `Q(s,a) + c_puct * P(s,a) * sqrt(N(s)) / (1 + n(s,a))`.
    Puct,
}

/// Hyperparameters controlling UCT/PUCT exploration, progressive widening, and virtual loss.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelectionPolicyConfig {
    pub rule: MctsSelectionRule,
    pub exploration_c: f64,
    pub first_play_urgency: f64,
    pub max_value_blend_alpha: f64,
    pub virtual_loss_unit: f64,
    pub enable_progressive_widening: bool,
    pub widening_coeff_k: f64,
    pub widening_exponent_alpha: f64,
    pub root_noise_epsilon: f64,
}

impl Default for SelectionPolicyConfig {
    fn default() -> Self {
        Self {
            rule: MctsSelectionRule::Puct,
            exploration_c: 1.414,
            first_play_urgency: 0.55,
            max_value_blend_alpha: 0.20,
            virtual_loss_unit: 1.0,
            enable_progressive_widening: true,
            widening_coeff_k: 2.0,
            widening_exponent_alpha: 0.50,
            root_noise_epsilon: 0.15,
        }
    }
}

/// Selection policy helper computing UCT/PUCT scores, progressive widening caps, and virtual loss updates.
#[derive(Debug, Clone)]
pub struct PuctPolicy {
    pub config: SelectionPolicyConfig,
}

impl Default for PuctPolicy {
    fn default() -> Self {
        Self::new(SelectionPolicyConfig::default())
    }
}

impl PuctPolicy {
    pub fn new(config: SelectionPolicyConfig) -> Self {
        Self { config }
    }

    /// Computes maximum active children permitted for a node with `parent_visits` under progressive widening:
    /// `max_children = ceil(k * (parent_visits + 1)^alpha)`.
    pub fn allowed_children_count(&self, parent_visits: u64, total_available: usize) -> usize {
        if !self.config.enable_progressive_widening {
            return total_available;
        }
        let base = ((parent_visits + 1) as f64).powf(self.config.widening_exponent_alpha);
        let cap = (self.config.widening_coeff_k * base).ceil().max(1.0) as usize;
        cap.min(total_available)
    }

    /// Computes the exploitation + exploration score for `child` under `parent_visits`.
    pub fn score_child(
        &self,
        parent_visits: u64,
        child: &ThoughtNode,
        child_rank_index: usize,
        sibling_count: usize,
        is_root_child: bool,
    ) -> f64 {
        let effective_n = (child.visit_count as f64) + child.virtual_loss;
        let q_mean = if effective_n <= 1e-9 {
            self.config
                .first_play_urgency
                .max(child.heuristic_value * 0.85)
        } else {
            child.virtual_adjusted_mean()
        };

        // Blend empirical mean Q with max observed rollout return to avoid overlooking sharp tactical wins.
        let q_value = if child.visit_count > 0 {
            (1.0 - self.config.max_value_blend_alpha) * q_mean
                + self.config.max_value_blend_alpha * child.max_value
        } else {
            q_mean
        };

        let prior = self.smoothed_prior(
            child.prior_prob(),
            child_rank_index,
            sibling_count,
            is_root_child,
        );
        let parent_n = (parent_visits.max(1)) as f64;

        let bonus = match self.config.rule {
            MctsSelectionRule::Uct => {
                if effective_n <= 1e-9 {
                    self.config.exploration_c * (parent_n.ln() + 1.0).sqrt() * 2.0
                } else {
                    self.config.exploration_c * (parent_n.ln().max(0.0) / effective_n).sqrt()
                }
            }
            MctsSelectionRule::Puct => {
                self.config.exploration_c * prior * parent_n.sqrt() / (1.0 + effective_n)
            }
        };

        q_value + bonus
    }

    /// Smooths root action priors with a deterministic quasi-Dirichlet exploration distribution
    /// so low-prior high-upside actions at the root still receive exploration budget.
    pub fn smoothed_prior(
        &self,
        raw_prior: f64,
        child_index: usize,
        sibling_count: usize,
        is_root_child: bool,
    ) -> f64 {
        let clamped = raw_prior.clamp(1e-6, 1.0);
        if !is_root_child || sibling_count <= 1 || self.config.root_noise_epsilon <= 1e-9 {
            return clamped;
        }
        // Deterministic Van der Corput / prime-ratio dispersion normalized across `sibling_count`.
        let weights_sum: f64 = (0..sibling_count).map(Self::quasi_noise_weight).sum();
        let noise = if weights_sum <= 1e-12 {
            1.0 / (sibling_count as f64)
        } else {
            Self::quasi_noise_weight(child_index) / weights_sum
        };
        let eps = self.config.root_noise_epsilon.clamp(0.0, 0.5);
        (1.0 - eps) * clamped + eps * noise
    }

    fn quasi_noise_weight(index: usize) -> f64 {
        // Golden-ratio fractional sequence mapped onto [0.35, 1.35] for smooth non-degenerate dispersion.
        let frac = (((index + 1) as f64) * std::f64::consts::TAU.recip() * 3.883_222_077).fract();
        0.35 + frac
    }

    /// Applies virtual loss along every node in `selected_path` to diversify concurrent/batched rollouts.
    pub fn apply_virtual_loss(&self, tree: &mut ThoughtTree, selected_path: &[ThoughtNodeId]) {
        for &nid in selected_path {
            if let Some(node) = tree.get_mut(nid) {
                node.virtual_loss += self.config.virtual_loss_unit;
            }
        }
    }

    /// Releases virtual loss previously applied along `selected_path`.
    pub fn clear_virtual_loss(&self, tree: &mut ThoughtTree, selected_path: &[ThoughtNodeId]) {
        for &nid in selected_path {
            if let Some(node) = tree.get_mut(nid) {
                node.virtual_loss = (node.virtual_loss - self.config.virtual_loss_unit).max(0.0);
            }
        }
    }
}
