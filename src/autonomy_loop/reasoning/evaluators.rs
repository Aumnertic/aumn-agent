use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::{AcceptanceSuite, ConditionExpr};
use crate::autonomy_loop::htn::domain::HtnDomain;
use crate::autonomy_loop::htn::world_state::{VariableBindings, WorldState};
use crate::autonomy_loop::reasoning::thought_tree::ReasoningActionProposal;
use crate::autonomy_loop::AutonomyResult;

/// Multi-criteria rubric scores normalized to `[0.0, 1.0]` for evaluating candidate thoughts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThoughtScoreCard {
    pub goal_progress: f64,
    pub contract_feasibility: f64,
    pub safety_alignment: f64,
    pub cost_efficiency: f64,
    pub composite_value: f64,
    pub epistemic_uncertainty: f64,
    pub is_terminal_goal: bool,
    pub risk_notes: Vec<String>,
}

/// Relative weights combining rubric dimensions into a single scalar value estimate `V(s) in [0, 1]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluatorWeights {
    pub goal_progress_weight: f64,
    pub feasibility_weight: f64,
    pub safety_weight: f64,
    pub efficiency_weight: f64,
    pub reference_cost_budget: f64,
}

impl Default for EvaluatorWeights {
    fn default() -> Self {
        Self {
            goal_progress_weight: 0.45,
            feasibility_weight: 0.25,
            safety_weight: 0.20,
            efficiency_weight: 0.10,
            reference_cost_budget: 50.0,
        }
    }
}

impl EvaluatorWeights {
    pub fn normalized(&self) -> (f64, f64, f64, f64) {
        let sum = (self.goal_progress_weight
            + self.feasibility_weight
            + self.safety_weight
            + self.efficiency_weight)
            .max(1e-9);
        (
            self.goal_progress_weight / sum,
            self.feasibility_weight / sum,
            self.safety_weight / sum,
            self.efficiency_weight / sum,
        )
    }
}

/// Domain-aware heuristic value estimator scoring world states and action proposals against
/// HTN operator contracts, safety guard conditions, and `AcceptanceSuite` progress.
#[derive(Debug, Clone)]
pub struct HeuristicValueEvaluator {
    pub weights: EvaluatorWeights,
    pub safety_invariants: Vec<(String, ConditionExpr)>,
    pub avoided_antipattern_tags: BTreeSet<String>,
}

impl Default for HeuristicValueEvaluator {
    fn default() -> Self {
        Self {
            weights: EvaluatorWeights::default(),
            safety_invariants: Vec::new(),
            avoided_antipattern_tags: BTreeSet::new(),
        }
    }
}

impl HeuristicValueEvaluator {
    pub fn new(weights: EvaluatorWeights) -> Self {
        Self {
            weights,
            safety_invariants: Vec::new(),
            avoided_antipattern_tags: BTreeSet::new(),
        }
    }

    pub fn with_safety_invariant(mut self, label: impl Into<String>, expr: ConditionExpr) -> Self {
        self.safety_invariants.push((label.into(), expr));
        self
    }

    pub fn register_avoided_tag(&mut self, tag: impl Into<String>) {
        self.avoided_antipattern_tags.insert(tag.into());
    }

    /// Evaluates a candidate `(state, optional proposal, cumulative_cost)` against `domain` and `goal_suite`.
    pub fn evaluate_state(
        &self,
        domain: &HtnDomain,
        goal_suite: &AcceptanceSuite,
        state: &WorldState,
        proposal: Option<&ReasoningActionProposal>,
        cumulative_cost: f64,
    ) -> AutonomyResult<ThoughtScoreCard> {
        let empty_bindings = VariableBindings::new();
        let (ac_report, goal_ratio) = goal_suite.evaluate(state, &empty_bindings)?;
        let is_terminal_goal = ac_report.passed;

        // 1. Contract feasibility: proportion of applicable primitive operators or proposal validity.
        let mut risk_notes = Vec::new();
        let contract_feasibility = if let Some(prop) = proposal
            && let Some(sig) = &prop.proposed_task
            && let Some(prim) = domain.get_primitive(&sig.name)
        {
            if let Some(bound) = sig.bind_formal_params(&prim.params, &empty_bindings)? {
                let pre = prim
                    .contract
                    .check_preconditions(&prim.name, state, &bound)?;
                if pre.passed {
                    1.0
                } else {
                    for v in &pre.violations {
                        risk_notes.push(format!("precondition `{}`: {}", v.rule_label, v.message));
                    }
                    let total = pre.checked_count.max(1) as f64;
                    ((total - pre.violations.len() as f64) / total).clamp(0.0, 1.0)
                }
            } else {
                0.2
            }
        } else {
            1.0
        };

        // 2. Safety alignment: check global safety invariants and Reflexion avoided-antipattern tags.
        let mut safety_score: f64 = 1.0;
        for (inv_label, inv_expr) in &self.safety_invariants {
            if let Some(diag) = inv_expr.evaluate_diagnostic(state, &empty_bindings)? {
                safety_score -= 0.45;
                risk_notes.push(format!("safety invariant `{inv_label}` violated: {diag}"));
            }
        }
        if let Some(prop) = proposal {
            for tag in &prop.tags {
                if self.avoided_antipattern_tags.contains(tag) {
                    safety_score -= 0.35;
                    risk_notes.push(format!("proposal carries avoided antipattern tag `{tag}`"));
                }
            }
        }
        let safety_alignment = safety_score.clamp(0.0, 1.0);

        // 3. Cost efficiency: smooth exponential decay relative to `reference_cost_budget`.
        let step_cost = proposal.map_or(0.0, |p| p.estimated_cost);
        let total_cost = (cumulative_cost + step_cost).max(0.0);
        let budget = self.weights.reference_cost_budget.max(1.0);
        let cost_efficiency = (-total_cost / (2.0 * budget)).exp().clamp(0.0, 1.0);

        let (w_prog, w_feas, w_safe, w_eff) = self.weights.normalized();
        let raw_composite = w_prog * goal_ratio
            + w_feas * contract_feasibility
            + w_safe * safety_alignment
            + w_eff * cost_efficiency;

        let composite_value = if is_terminal_goal && safety_alignment >= 0.99 {
            raw_composite.max(0.95).clamp(0.0, 1.0)
        } else if safety_alignment <= 0.1 {
            (raw_composite * 0.25).clamp(0.0, 1.0)
        } else {
            raw_composite.clamp(0.0, 1.0)
        };

        // Uncertainty increases when feasibility is partial or prior probability is low.
        let prior_conf = proposal.map_or(0.8, |p| p.prior_probability);
        let epistemic_uncertainty =
            (1.0 - 0.5 * (prior_conf + contract_feasibility)).clamp(0.05, 0.95);

        Ok(ThoughtScoreCard {
            goal_progress: goal_ratio,
            contract_feasibility,
            safety_alignment,
            cost_efficiency,
            composite_value,
            epistemic_uncertainty,
            is_terminal_goal,
            risk_notes,
        })
    }
}

/// Self-consistency voting aggregator combining multiple independent judge/rollout scores
/// with trimmed mean and inter-judge disagreement calibration.
#[derive(Debug, Clone, Default)]
pub struct ConsensusVoteEvaluator {
    pub trim_extremes: bool,
    pub uncertainty_disagreement_penalty: f64,
}

impl ConsensusVoteEvaluator {
    pub fn new(trim_extremes: bool, uncertainty_disagreement_penalty: f64) -> Self {
        Self {
            trim_extremes,
            uncertainty_disagreement_penalty: uncertainty_disagreement_penalty.clamp(0.0, 1.0),
        }
    }

    /// Aggregates `samples` (each in `[0.0, 1.0]`) into `(consensus_score, std_dev_uncertainty)`.
    pub fn aggregate(&self, samples: &[f64]) -> (f64, f64) {
        if samples.is_empty() {
            return (0.0, 1.0);
        }
        let mut sorted: Vec<f64> = samples.iter().map(|v| v.clamp(0.0, 1.0)).collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        let active_slice = if self.trim_extremes && sorted.len() >= 5 {
            &sorted[1..sorted.len() - 1]
        } else {
            &sorted[..]
        };

        let mean = active_slice.iter().sum::<f64>() / (active_slice.len() as f64);
        let variance = active_slice
            .iter()
            .map(|x| {
                let d = *x - mean;
                d * d
            })
            .sum::<f64>()
            / (active_slice.len() as f64);
        let std_dev = variance.sqrt();

        let risk_adjusted =
            (mean - self.uncertainty_disagreement_penalty * std_dev).clamp(0.0, 1.0);
        (risk_adjusted, std_dev.clamp(0.0, 1.0))
    }
}
