use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::ConditionExpr;
use crate::autonomy_loop::htn::world_state::{VariableBindings, WorldState};
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Epistemic lifecycle state of a competing root-cause or architectural hypothesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HypothesisStatus {
    Active,
    Leading,
    Confirmed,
    Falsified,
    Retired,
}

/// Strength of prediction linking a `Hypothesis` to an observable `ConditionExpr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredictionPolarity {
    /// Strict Popperian necessity: if observed false, the hypothesis is immediately `Falsified`.
    MustHold,
    /// Probabilistic correlation: observing true boosts likelihood (`p_true_given_h`), false lowers it.
    LikelyHold,
    /// Strict Popperian impossibility: if observed true, the hypothesis is immediately `Falsified`.
    MustNotHold,
}

/// Testable observable implication asserted by a `Hypothesis`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestablePrediction {
    pub observable_id: String,
    pub description: String,
    pub probe_condition: ConditionExpr,
    pub polarity: PredictionPolarity,
    /// `P(observable = true | Hypothesis)` in `(0.0, 1.0)`.
    pub likelihood_if_true: f64,
}

impl TestablePrediction {
    pub fn must_hold(
        observable_id: impl Into<String>,
        description: impl Into<String>,
        probe_condition: ConditionExpr,
    ) -> Self {
        Self {
            observable_id: observable_id.into(),
            description: description.into(),
            probe_condition,
            polarity: PredictionPolarity::MustHold,
            likelihood_if_true: 0.99,
        }
    }

    pub fn must_not_hold(
        observable_id: impl Into<String>,
        description: impl Into<String>,
        probe_condition: ConditionExpr,
    ) -> Self {
        Self {
            observable_id: observable_id.into(),
            description: description.into(),
            probe_condition,
            polarity: PredictionPolarity::MustNotHold,
            likelihood_if_true: 0.01,
        }
    }

    pub fn likely_hold(
        observable_id: impl Into<String>,
        description: impl Into<String>,
        probe_condition: ConditionExpr,
        likelihood_if_true: f64,
    ) -> Self {
        Self {
            observable_id: observable_id.into(),
            description: description.into(),
            probe_condition,
            polarity: PredictionPolarity::LikelyHold,
            likelihood_if_true: likelihood_if_true.clamp(0.02, 0.98),
        }
    }
}

/// Candidate explanation or strategy hypothesis tracked under Bayesian + Popperian evidence updates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hypothesis {
    pub id: String,
    pub title: String,
    pub explanation: String,
    pub prior_prob: f64,
    pub posterior_prob: f64,
    pub status: HypothesisStatus,
    pub predictions: BTreeMap<String, TestablePrediction>,
    pub supporting_evidence_ids: Vec<String>,
    pub falsifying_evidence_id: Option<String>,
    pub proposed_remediation_tag: Option<String>,
}

impl Hypothesis {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        explanation: impl Into<String>,
        prior_prob: f64,
    ) -> Self {
        let clamped = prior_prob.clamp(1e-4, 1.0);
        Self {
            id: id.into(),
            title: title.into(),
            explanation: explanation.into(),
            prior_prob: clamped,
            posterior_prob: clamped,
            status: HypothesisStatus::Active,
            predictions: BTreeMap::new(),
            supporting_evidence_ids: Vec::new(),
            falsifying_evidence_id: None,
            proposed_remediation_tag: None,
        }
    }

    pub fn with_prediction(mut self, prediction: TestablePrediction) -> Self {
        self.predictions
            .insert(prediction.observable_id.clone(), prediction);
        self
    }

    pub fn with_remediation_tag(mut self, tag: impl Into<String>) -> Self {
        self.proposed_remediation_tag = Some(tag.into());
        self
    }

    /// Returns `P(observed_outcome | self)` and whether `observed_outcome` strictly falsifies `self`.
    /// Unmentioned observables use a neutral uninformative likelihood of `0.50`.
    pub fn evaluate_likelihood(&self, observable_id: &str, observed_true: bool) -> (f64, bool) {
        let Some(pred) = self.predictions.get(observable_id) else {
            return (0.50, false);
        };
        match pred.polarity {
            PredictionPolarity::MustHold => {
                if observed_true {
                    (pred.likelihood_if_true.max(0.95), false)
                } else {
                    (0.0, true)
                }
            }
            PredictionPolarity::MustNotHold => {
                if observed_true {
                    (0.0, true)
                } else {
                    ((1.0 - pred.likelihood_if_true).max(0.95), false)
                }
            }
            PredictionPolarity::LikelyHold => {
                let p = if observed_true {
                    pred.likelihood_if_true
                } else {
                    1.0 - pred.likelihood_if_true
                };
                (p.clamp(0.01, 0.99), false)
            }
        }
    }
}

/// Empirical observation recorded from an experiment or runtime telemetry probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub evidence_id: String,
    pub experiment_id: String,
    pub observable_id: String,
    pub observed_true: bool,
    pub summary: String,
    pub timestamp_ms: u64,
    pub falsified_hypotheses: Vec<String>,
}

/// Summary snapshot of belief convergence across the `HypothesisLedger`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HypothesisConvergenceReport {
    pub active_count: usize,
    pub falsified_count: usize,
    pub posterior_entropy_bits: f64,
    pub leading_hypothesis_id: Option<String>,
    pub leading_posterior: f64,
    pub converged: bool,
}

/// Scientific Hypothesis-Experiment-Falsification tracker maintaining normalized Bayesian posteriors
/// and Popperian refutation audit logs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HypothesisLedger {
    hypotheses: BTreeMap<String, Hypothesis>,
    evidence_log: Vec<EvidenceRecord>,
    pub confirmation_posterior_threshold: f64,
    pub max_convergence_entropy_bits: f64,
}

impl Default for HypothesisLedger {
    fn default() -> Self {
        Self::new(0.85, 0.65)
    }
}

impl HypothesisLedger {
    pub fn new(
        confirmation_posterior_threshold: f64,
        max_convergence_entropy_bits: f64,
    ) -> Self {
        Self {
            hypotheses: BTreeMap::new(),
            evidence_log: Vec::new(),
            confirmation_posterior_threshold: confirmation_posterior_threshold.clamp(0.51, 0.999),
            max_convergence_entropy_bits: max_convergence_entropy_bits.max(0.01),
        }
    }

    pub fn hypotheses(&self) -> &BTreeMap<String, Hypothesis> {
        &self.hypotheses
    }

    pub fn get(&self, id: &str) -> Option<&Hypothesis> {
        self.hypotheses.get(id)
    }

    pub fn evidence_log(&self) -> &[EvidenceRecord] {
        &self.evidence_log
    }

    pub fn active_hypotheses(&self) -> Vec<&Hypothesis> {
        self.hypotheses
            .values()
            .filter(|h| {
                !matches!(
                    h.status,
                    HypothesisStatus::Falsified | HypothesisStatus::Retired
                )
            })
            .collect()
    }

    /// Registers a new competing hypothesis and renormalizes posteriors across non-falsified hypotheses.
    pub fn register_hypothesis(&mut self, hypothesis: Hypothesis) -> AutonomyResult<()> {
        if self.hypotheses.contains_key(&hypothesis.id) {
            return Err(AutonomyError::InvalidDomain(format!(
                "duplicate hypothesis `{}`",
                hypothesis.id
            )));
        }
        self.hypotheses.insert(hypothesis.id.clone(), hypothesis);
        self.renormalize_and_update_statuses();
        Ok(())
    }

    /// Evaluates all registered observable probes matching `observable_id` directly against `world_state`,
    /// then updates Bayesian posteriors and Popperian falsifications.
    pub fn observe_from_world_state(
        &mut self,
        evidence_id: impl Into<String>,
        experiment_id: impl Into<String>,
        observable_id: &str,
        world_state: &WorldState,
        timestamp_ms: u64,
    ) -> AutonomyResult<EvidenceRecord> {
        let probe_expr = self
            .hypotheses
            .values()
            .find_map(|h| h.predictions.get(observable_id).map(|p| p.probe_condition.clone()))
            .ok_or_else(|| {
                AutonomyError::InvalidDomain(format!(
                    "no hypothesis defines observable `{observable_id}`"
                ))
            })?;

        let observed_true = probe_expr.is_satisfied(world_state, &VariableBindings::new())?;
        let summary = format!("world_state probe `{observable_id}` evaluated to {observed_true}");
        Ok(self.record_observation(
            evidence_id,
            experiment_id,
            observable_id,
            observed_true,
            summary,
            timestamp_ms,
        ))
    }

    /// Records a binary experimental observation `(observable_id, observed_true)`, performing
    /// Popperian falsification + Bayes' rule posterior update across all surviving hypotheses.
    pub fn record_observation(
        &mut self,
        evidence_id: impl Into<String>,
        experiment_id: impl Into<String>,
        observable_id: impl Into<String>,
        observed_true: bool,
        summary: impl Into<String>,
        timestamp_ms: u64,
    ) -> EvidenceRecord {
        let ev_id = evidence_id.into();
        let obs_id = observable_id.into();
        let mut falsified_now = Vec::new();

        for hyp in self.hypotheses.values_mut() {
            if matches!(
                hyp.status,
                HypothesisStatus::Falsified | HypothesisStatus::Retired
            ) {
                continue;
            }
            let (likelihood, strictly_falsified) = hyp.evaluate_likelihood(&obs_id, observed_true);
            if strictly_falsified {
                hyp.status = HypothesisStatus::Falsified;
                hyp.posterior_prob = 0.0;
                hyp.falsifying_evidence_id = Some(ev_id.clone());
                falsified_now.push(hyp.id.clone());
            } else {
                hyp.posterior_prob *= likelihood;
                if likelihood > 0.50 {
                    hyp.supporting_evidence_ids.push(ev_id.clone());
                }
            }
        }

        self.renormalize_and_update_statuses();

        let record = EvidenceRecord {
            evidence_id: ev_id,
            experiment_id: experiment_id.into(),
            observable_id: obs_id,
            observed_true,
            summary: summary.into(),
            timestamp_ms,
            falsified_hypotheses: falsified_now,
        };
        self.evidence_log.push(record.clone());
        record
    }

    /// Computes Shannon entropy in bits `H(P) = -sum P(H_i) log2 P(H_i)` and checks convergence.
    pub fn convergence_report(&self) -> HypothesisConvergenceReport {
        let mut active_count = 0usize;
        let mut falsified_count = 0usize;
        let mut entropy_bits = 0.0;
        let mut leading: Option<(&str, f64)> = None;

        for hyp in self.hypotheses.values() {
            if hyp.status == HypothesisStatus::Falsified {
                falsified_count += 1;
                continue;
            }
            if hyp.status == HypothesisStatus::Retired {
                continue;
            }
            active_count += 1;
            let p = hyp.posterior_prob;
            if p > 1e-12 {
                entropy_bits -= p * p.log2();
            }
            if leading.is_none_or(|(_, best_p)| p > best_p) {
                leading = Some((hyp.id.as_str(), p));
            }
        }

        let (leading_id, leading_p) = match leading {
            Some((id, p)) => (Some(id.to_string()), p),
            None => (None, 0.0),
        };

        let converged = active_count == 1
            || (leading_p >= self.confirmation_posterior_threshold
                && entropy_bits <= self.max_convergence_entropy_bits);

        HypothesisConvergenceReport {
            active_count,
            falsified_count,
            posterior_entropy_bits: entropy_bits.max(0.0),
            leading_hypothesis_id: leading_id,
            leading_posterior: leading_p,
            converged,
        }
    }

    fn renormalize_and_update_statuses(&mut self) {
        let mass: f64 = self
            .hypotheses
            .values()
            .filter(|h| {
                !matches!(
                    h.status,
                    HypothesisStatus::Falsified | HypothesisStatus::Retired
                )
            })
            .map(|h| h.posterior_prob)
            .sum();

        if mass <= 1e-15 {
            // If unnormalized mass collapsed without explicit falsification, fall back to uniform over non-falsified.
            let surviving = self
                .hypotheses
                .values()
                .filter(|h| {
                    !matches!(
                        h.status,
                        HypothesisStatus::Falsified | HypothesisStatus::Retired
                    )
                })
                .count();
            if surviving > 0 {
                let unif = 1.0 / (surviving as f64);
                for h in self.hypotheses.values_mut() {
                    if !matches!(
                        h.status,
                        HypothesisStatus::Falsified | HypothesisStatus::Retired
                    ) {
                        h.posterior_prob = unif;
                    }
                }
            }
        } else {
            for h in self.hypotheses.values_mut() {
                if !matches!(
                    h.status,
                    HypothesisStatus::Falsified | HypothesisStatus::Retired
                ) {
                    h.posterior_prob /= mass;
                }
            }
        }

        // Identify top non-falsified hypothesis and update Active / Leading / Confirmed badges.
        let top_id = self
            .hypotheses
            .values()
            .filter(|h| {
                !matches!(
                    h.status,
                    HypothesisStatus::Falsified | HypothesisStatus::Retired
                )
            })
            .max_by(|a, b| {
                a.posterior_prob
                    .partial_cmp(&b.posterior_prob)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|h| (h.id.clone(), h.posterior_prob));

        let surviving_count = self
            .hypotheses
            .values()
            .filter(|h| {
                !matches!(
                    h.status,
                    HypothesisStatus::Falsified | HypothesisStatus::Retired
                )
            })
            .count();

        for h in self.hypotheses.values_mut() {
            if matches!(
                h.status,
                HypothesisStatus::Falsified | HypothesisStatus::Retired
            ) {
                continue;
            }
            if let Some((ref tid, top_p)) = top_id
                && &h.id == tid
            {
                if surviving_count == 1 || top_p >= self.confirmation_posterior_threshold {
                    h.status = HypothesisStatus::Confirmed;
                } else {
                    h.status = HypothesisStatus::Leading;
                }
            } else {
                h.status = HypothesisStatus::Active;
            }
        }
    }
}
