use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::AcceptanceSuite;
use crate::autonomy_loop::htn::domain::{HtnDomain, PrimitiveOperator, TaskSignature, Term};
use crate::autonomy_loop::htn::world_state::{VariableBindings, WorldState};
use crate::autonomy_loop::reasoning::evaluators::HeuristicValueEvaluator;
use crate::autonomy_loop::reasoning::thought_tree::ReasoningActionProposal;
use crate::autonomy_loop::AutonomyResult;

/// Simulated trace step produced during a lookahead or MCTS playout rollout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutStep {
    pub step_index: usize,
    pub action_label: String,
    pub step_value: f64,
    pub state_fingerprint: String,
}

/// Terminal summary returned by a multi-step rollout playout from a candidate `ThoughtNode`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutOutcome {
    pub steps: Vec<RolloutStep>,
    pub terminal_value: f64,
    pub discounted_return: f64,
    pub reached_goal: bool,
    pub final_state: WorldState,
}

/// Policy configuration governing candidate action instantiation and rollout discounting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutConfig {
    pub discount_gamma: f64,
    pub max_rollout_horizon: usize,
    pub softmax_temperature: f64,
}

impl Default for RolloutConfig {
    fn default() -> Self {
        Self {
            discount_gamma: 0.96,
            max_rollout_horizon: 6,
            softmax_temperature: 0.5,
        }
    }
}

/// Bridges `ThoughtTree` / MCTS search with an `HtnDomain` by instantiating applicable primitive
/// action proposals over registered argument universes and simulating transactional contract effects.
#[derive(Debug, Clone)]
pub struct DomainRolloutSimulator {
    pub config: RolloutConfig,
    /// Candidate ground argument values keyed by formal parameter name (e.g., `"service" -> ["core", "auth"]`).
    pub parameter_domains: BTreeMap<String, Vec<String>>,
    /// Extra custom non-primitive thought proposals keyed by trigger fluent or unconditional (`"*"`).
    pub registered_operators: Vec<String>,
}

impl Default for DomainRolloutSimulator {
    fn default() -> Self {
        Self::new(RolloutConfig::default())
    }
}

impl DomainRolloutSimulator {
    pub fn new(config: RolloutConfig) -> Self {
        Self {
            config,
            parameter_domains: BTreeMap::new(),
            registered_operators: Vec::new(),
        }
    }

    pub fn with_param_values(
        mut self,
        param_name: impl Into<String>,
        values: Vec<String>,
    ) -> Self {
        self.parameter_domains.insert(param_name.into(), values);
        self
    }

    pub fn register_operator_for_search(&mut self, operator_name: impl Into<String>) {
        let name = operator_name.into();
        if !self.registered_operators.contains(&name) {
            self.registered_operators.push(name);
        }
    }

    /// Generates all precondition-feasible `ReasoningActionProposal`s from `state`,
    /// normalizing prior probabilities via temperature-scaled softmax over cost efficiency.
    pub fn propose_applicable_actions(
        &self,
        domain: &HtnDomain,
        state: &WorldState,
    ) -> AutonomyResult<Vec<ReasoningActionProposal>> {
        let mut raw_proposals: Vec<(ReasoningActionProposal, f64)> = Vec::new();
        let empty_bindings = VariableBindings::new();

        for op_name in &self.registered_operators {
            let Some(prim) = domain.get_primitive(op_name) else {
                continue;
            };
            let groundings = self.enumerate_groundings(prim);
            for args in groundings {
                let sig = TaskSignature::new(
                    prim.name.clone(),
                    args.iter().cloned().map(Term::Ground).collect(),
                );
                let Some(bound) = sig.bind_formal_params(&prim.params, &empty_bindings)? else {
                    continue;
                };
                let pre = prim
                    .contract
                    .check_preconditions(&prim.name, state, &bound)?;
                if !pre.passed {
                    continue;
                }

                // Skip no-op transitions that leave the world state fingerprint identical.
                let mut probe = state.fork_lightweight();
                let mut valid = true;
                for eff in &prim.contract.effects {
                    if eff.apply(&mut probe, &bound).is_err() {
                        valid = false;
                        break;
                    }
                }
                if !valid || probe.fingerprint() == state.fingerprint() {
                    continue;
                }

                let cost = f64::from(prim.cost_units).max(1.0);
                let logit = -cost / (25.0 * self.config.softmax_temperature.max(0.05));
                let prop = ReasoningActionProposal::new(
                    sig.to_string(),
                    if prim.description.is_empty() {
                        format!("Execute primitive `{}` via `{}`", prim.name, prim.tool_binding)
                    } else {
                        prim.description.clone()
                    },
                    Some(sig),
                    1.0,
                )
                .with_cost(cost)
                .with_tag(prim.tool_binding.clone());
                raw_proposals.push((prop, logit));
            }
        }

        if raw_proposals.is_empty() {
            return Ok(Vec::new());
        }

        // Compute numerically stable softmax prior probabilities across applicable actions.
        let max_logit = raw_proposals
            .iter()
            .map(|(_, l)| *l)
            .fold(f64::NEG_INFINITY, f64::max);
        let weights: Vec<f64> = raw_proposals
            .iter()
            .map(|(_, l)| (l - max_logit).exp())
            .collect();
        let sum_w: f64 = weights.iter().sum::<f64>().max(1e-12);

        let mut proposals: Vec<ReasoningActionProposal> = raw_proposals
            .into_iter()
            .zip(weights)
            .map(|((mut p, _), w)| {
                p.prior_probability = (w / sum_w).clamp(1e-6, 1.0);
                p
            })
            .collect();

        proposals.sort_by(|a, b| {
            b.prior_probability
                .partial_cmp(&a.prior_probability)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.label.cmp(&b.label))
        });
        Ok(proposals)
    }

    /// Simulates a single proposed action transactionally on a fork of `state`.
    pub fn simulate_single_step(
        &self,
        domain: &HtnDomain,
        state: &WorldState,
        proposal: &ReasoningActionProposal,
    ) -> AutonomyResult<Option<WorldState>> {
        let Some(sig) = &proposal.proposed_task else {
            return Ok(None);
        };
        let Some(prim) = domain.get_primitive(&sig.name) else {
            return Ok(None);
        };
        let empty = VariableBindings::new();
        let Some(bound) = sig.bind_formal_params(&prim.params, &empty)? else {
            return Ok(None);
        };
        let mut next = state.fork_lightweight();
        match prim
            .contract
            .apply_transactionally(&prim.name, &mut next, &bound)
        {
            Ok(()) => Ok(Some(next)),
            Err(_) => Ok(None),
        }
    }

    /// Executes a bounded greedy rollout playout up to `horizon` steps without revisiting states.
    pub fn greedy_rollout(
        &self,
        domain: &HtnDomain,
        goal_suite: &AcceptanceSuite,
        evaluator: &HeuristicValueEvaluator,
        start_state: &WorldState,
        horizon: usize,
    ) -> AutonomyResult<RolloutOutcome> {
        let cap = horizon.min(self.config.max_rollout_horizon);
        let mut cur_state = start_state.fork_lightweight();
        let mut visited_fps = std::collections::BTreeSet::new();
        visited_fps.insert(cur_state.fingerprint());

        let init_card = evaluator.evaluate_state(domain, goal_suite, &cur_state, None, 0.0)?;
        if init_card.is_terminal_goal || cap == 0 {
            return Ok(RolloutOutcome {
                steps: Vec::new(),
                terminal_value: init_card.composite_value,
                discounted_return: init_card.composite_value,
                reached_goal: init_card.is_terminal_goal,
                final_state: cur_state,
            });
        }

        let mut steps = Vec::new();
        let mut cumulative_cost = 0.0;
        let mut terminal_value = init_card.composite_value;
        let mut reached_goal = false;
        let mut gamma_pow = 1.0;
        let mut discounted_acc = 0.0;
        let mut discount_norm = 0.0;

        for step_idx in 0..cap {
            let candidates = self.propose_applicable_actions(domain, &cur_state)?;
            let mut best_choice: Option<(ReasoningActionProposal, WorldState, f64, bool)> = None;

            for prop in candidates {
                let Some(nxt) = self.simulate_single_step(domain, &cur_state, &prop)? else {
                    continue;
                };
                if visited_fps.contains(&nxt.fingerprint()) {
                    continue;
                }
                let card = evaluator.evaluate_state(
                    domain,
                    goal_suite,
                    &nxt,
                    Some(&prop),
                    cumulative_cost,
                )?;
                let is_better = match &best_choice {
                    None => true,
                    Some((_, _, best_v, best_g)) => {
                        (card.is_terminal_goal && !*best_g) || card.composite_value > *best_v
                    }
                };
                if is_better {
                    best_choice = Some((prop, nxt, card.composite_value, card.is_terminal_goal));
                }
            }

            let Some((chosen_prop, chosen_state, val, is_goal)) = best_choice else {
                break;
            };
            cumulative_cost += chosen_prop.estimated_cost;
            let fp = chosen_state.fingerprint();
            visited_fps.insert(fp.clone());

            gamma_pow *= self.config.discount_gamma;
            discounted_acc += gamma_pow * val;
            discount_norm += gamma_pow;

            steps.push(RolloutStep {
                step_index: step_idx,
                action_label: chosen_prop.label,
                step_value: val,
                state_fingerprint: fp,
            });

            cur_state = chosen_state;
            terminal_value = val;
            if is_goal {
                reached_goal = true;
                break;
            }
        }

        let discounted_return = if discount_norm <= 1e-9 {
            terminal_value
        } else {
            (0.5 * terminal_value + 0.5 * (discounted_acc / discount_norm)).clamp(0.0, 1.0)
        };

        Ok(RolloutOutcome {
            steps,
            terminal_value,
            discounted_return,
            reached_goal,
            final_state: cur_state,
        })
    }

    fn enumerate_groundings(&self, prim: &PrimitiveOperator) -> Vec<Vec<String>> {
        if prim.params.is_empty() {
            return vec![Vec::new()];
        }
        let mut results: Vec<Vec<String>> = vec![Vec::new()];
        for param in &prim.params {
            let Some(values) = self.parameter_domains.get(param) else {
                return Vec::new();
            };
            if values.is_empty() {
                return Vec::new();
            }
            let mut next_results = Vec::with_capacity(results.len() * values.len());
            for prefix in &results {
                for val in values {
                    let mut extended = prefix.clone();
                    extended.push(val.clone());
                    next_results.push(extended);
                }
            }
            results = next_results;
        }
        results
    }
}
