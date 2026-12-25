use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::domain::TaskSignature;
use crate::autonomy_loop::reasoning::hypothesis::HypothesisLedger;

/// Diagnostic probe or controlled test action designed to discriminate among competing hypotheses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateExperiment {
    pub experiment_id: String,
    pub title: String,
    pub observable_id: String,
    pub probe_task: Option<TaskSignature>,
    pub cost_units: f64,
    pub repeatable: bool,
}

impl CandidateExperiment {
    pub fn new(
        experiment_id: impl Into<String>,
        title: impl Into<String>,
        observable_id: impl Into<String>,
        cost_units: f64,
    ) -> Self {
        Self {
            experiment_id: experiment_id.into(),
            title: title.into(),
            observable_id: observable_id.into(),
            probe_task: None,
            cost_units: cost_units.max(0.1),
            repeatable: false,
        }
    }

    pub fn with_probe_task(mut self, probe_task: TaskSignature) -> Self {
        self.probe_task = Some(probe_task);
        self
    }

    pub fn repeatable(mut self) -> Self {
        self.repeatable = true;
        self
    }
}

/// Information-theoretic evaluation of a `CandidateExperiment` against the current `HypothesisLedger`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentUtilityScore {
    pub experiment_id: String,
    pub observable_id: String,
    /// Marginal probability `P(O = true)` across current active hypothesis posteriors.
    pub marginal_prob_true: f64,
    /// Expected Shannon Mutual Information `I(H; O | experiment)` in bits.
    pub expected_info_gain_bits: f64,
    /// Expected posterior probability mass strictly falsified in a single run.
    pub expected_falsified_mass: f64,
    /// Cost-normalized utility score driving experiment prioritization.
    pub utility_score: f64,
}

/// Active scientific experiment designer ranking diagnostic probes by expected Shannon information
/// gain and Popperian falsification power per unit cost.
#[derive(Debug, Clone)]
pub struct ExperimentDesigner {
    pub cost_exponent_beta: f64,
    pub falsification_bonus_weight: f64,
}

impl Default for ExperimentDesigner {
    fn default() -> Self {
        Self {
            cost_exponent_beta: 0.35,
            falsification_bonus_weight: 0.40,
        }
    }
}

impl ExperimentDesigner {
    pub fn new(cost_exponent_beta: f64, falsification_bonus_weight: f64) -> Self {
        Self {
            cost_exponent_beta: cost_exponent_beta.clamp(0.0, 2.0),
            falsification_bonus_weight: falsification_bonus_weight.max(0.0),
        }
    }

    /// Evaluates a single `CandidateExperiment` against `ledger`, computing exact Mutual Information
    /// `I(H; O) = H(H) - P(O=1) H(H | O=1) - P(O=0) H(H | O=0)` and expected Popperian refutation mass.
    pub fn score_experiment(
        &self,
        ledger: &HypothesisLedger,
        experiment: &CandidateExperiment,
    ) -> ExperimentUtilityScore {
        let active = ledger.active_hypotheses();
        if active.len() <= 1 {
            return ExperimentUtilityScore {
                experiment_id: experiment.experiment_id.clone(),
                observable_id: experiment.observable_id.clone(),
                marginal_prob_true: 0.5,
                expected_info_gain_bits: 0.0,
                expected_falsified_mass: 0.0,
                utility_score: 0.0,
            };
        }

        let prior_entropy = shannon_entropy_bits(active.iter().map(|h| h.posterior_prob));

        // Compute unnormalized joint weights for outcome O = true and O = false.
        let mut unnorm_true = Vec::with_capacity(active.len());
        let mut unnorm_false = Vec::with_capacity(active.len());
        let mut falsified_mass_if_true = 0.0;
        let mut falsified_mass_if_false = 0.0;

        for hyp in &active {
            let prior = hyp.posterior_prob;
            let (p_true_given_h, falsified_on_true) =
                hyp.evaluate_likelihood(&experiment.observable_id, true);
            let (p_false_given_h, falsified_on_false) =
                hyp.evaluate_likelihood(&experiment.observable_id, false);

            // Normalize per-hypothesis likelihood pair so P(O=1|H) + P(O=0|H) = 1.0 even with clamped floors.
            let pair_sum = (p_true_given_h + p_false_given_h).max(1e-12);
            let l_true = if falsified_on_true {
                0.0
            } else {
                p_true_given_h / pair_sum
            };
            let l_false = if falsified_on_false {
                0.0
            } else {
                p_false_given_h / pair_sum
            };

            if falsified_on_true {
                falsified_mass_if_true += prior;
            }
            if falsified_on_false {
                falsified_mass_if_false += prior;
            }

            unnorm_true.push(prior * l_true);
            unnorm_false.push(prior * l_false);
        }

        let p_obs_true: f64 = unnorm_true.iter().sum();
        let p_obs_false: f64 = unnorm_false.iter().sum();
        let total_marginal = (p_obs_true + p_obs_false).max(1e-12);
        let norm_p_true = p_obs_true / total_marginal;
        let norm_p_false = p_obs_false / total_marginal;

        let post_entropy_true = if p_obs_true <= 1e-12 {
            0.0
        } else {
            shannon_entropy_bits(unnorm_true.iter().map(|w| *w / p_obs_true))
        };
        let post_entropy_false = if p_obs_false <= 1e-12 {
            0.0
        } else {
            shannon_entropy_bits(unnorm_false.iter().map(|w| *w / p_obs_false))
        };

        let expected_post_entropy =
            norm_p_true * post_entropy_true + norm_p_false * post_entropy_false;
        let info_gain = (prior_entropy - expected_post_entropy).max(0.0);

        let expected_falsified_mass =
            norm_p_true * falsified_mass_if_true + norm_p_false * falsified_mass_if_false;

        let cost_denom = experiment
            .cost_units
            .max(0.1)
            .powf(self.cost_exponent_beta);
        let raw_numerator = info_gain + self.falsification_bonus_weight * expected_falsified_mass;
        let utility_score = raw_numerator / cost_denom;

        ExperimentUtilityScore {
            experiment_id: experiment.experiment_id.clone(),
            observable_id: experiment.observable_id.clone(),
            marginal_prob_true: norm_p_true,
            expected_info_gain_bits: info_gain,
            expected_falsified_mass,
            utility_score,
        }
    }

    /// Ranks all unexecuted (or repeatable) candidate experiments descending by `utility_score`.
    pub fn rank_experiments(
        &self,
        ledger: &HypothesisLedger,
        candidates: &[CandidateExperiment],
    ) -> Vec<ExperimentUtilityScore> {
        let already_run: BTreeSet<&str> = ledger
            .evidence_log()
            .iter()
            .map(|e| e.experiment_id.as_str())
            .collect();

        let mut scored: Vec<ExperimentUtilityScore> = candidates
            .iter()
            .filter(|c| c.repeatable || !already_run.contains(c.experiment_id.as_str()))
            .map(|c| self.score_experiment(ledger, c))
            .collect();

        scored.sort_by(|a, b| {
            b.utility_score
                .partial_cmp(&a.utility_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.experiment_id.cmp(&b.experiment_id))
        });
        scored
    }

    /// Synthesizes default one-shot probe experiments for every distinct `observable_id`
    /// declared across active hypotheses in `ledger`.
    pub fn synthesize_probes_from_ledger(
        &self,
        ledger: &HypothesisLedger,
        default_cost: f64,
    ) -> Vec<CandidateExperiment> {
        let mut seen_observables = BTreeSet::new();
        let mut probes = Vec::new();
        for hyp in ledger.active_hypotheses() {
            for (obs_id, pred) in &hyp.predictions {
                if seen_observables.insert(obs_id.clone()) {
                    probes.push(CandidateExperiment::new(
                        format!("probe_{obs_id}"),
                        format!("Verify observable `{obs_id}` ({})", pred.description),
                        obs_id.clone(),
                        default_cost,
                    ));
                }
            }
        }
        probes
    }
}

fn shannon_entropy_bits(probs: impl Iterator<Item = f64>) -> f64 {
    let mut h = 0.0;
    for p in probs {
        if p > 1e-12 {
            h -= p * p.log2();
        }
    }
    h.max(0.0)
}
