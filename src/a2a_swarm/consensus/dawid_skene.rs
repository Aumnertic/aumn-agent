//! Dawid-Skene Expectation-Maximization (EM) Multi-Agent Truth Inference & Temperature-Scaled
//! Epistemic Confidence Calibration (`DawidSkeneEstimator`, `TemperatureCalibrator`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::topology::AgentId;

/// Categorical annotation `(item_id, agent_id, chosen_label)` observed across a multi-agent ensemble.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAnnotation {
    /// Task or question identifier.
    pub item_id: String,
    /// Annotating / voting agent ID.
    pub agent_id: AgentId,
    /// Discrete answer class or verdict label selected by the agent.
    pub label: String,
}

impl AgentAnnotation {
    /// Creates a new [`AgentAnnotation`].
    pub fn new(
        item_id: impl Into<String>,
        agent_id: impl Into<String>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            item_id: item_id.into(),
            agent_id: agent_id.into(),
            label: label.into(),
        }
    }
}

/// Converged Dawid-Skene EM posterior report estimating latent ground-truth distributions and
/// per-agent confusion matrices.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DawidSkeneReport {
    /// Posterior probability distribution `P(T_i = label)` per `item_id`.
    pub item_posteriors: BTreeMap<String, BTreeMap<String, f64>>,
    /// Maximum-a-posteriori (MAP) inferred true label per `item_id`.
    pub map_labels: BTreeMap<String, String>,
    /// Estimated class prior probabilities `P(label)`.
    pub class_priors: BTreeMap<String, f64>,
    /// Per-agent confusion matrix `confusion[agent_id][true_label][observed_label] = P(obs | true)`.
    pub agent_confusion_matrices: BTreeMap<AgentId, BTreeMap<String, BTreeMap<String, f64>>>,
    /// Diagonal accuracy trace `mean_c P(obs = c | true = c)` per agent.
    pub agent_reliability_diagonal: BTreeMap<AgentId, f64>,
    /// Number of EM iterations executed until convergence.
    pub iterations: usize,
    /// Final data log-likelihood.
    pub log_likelihood: f64,
}

/// Dawid & Skene (1979) Expectation-Maximization solver inferring latent truth from noisy or
/// systematically biased multi-agent categorical votes.
#[derive(Debug, Clone)]
pub struct DawidSkeneEstimator {
    /// Dirichlet Laplace smoothing pseudocount (`> 0.0`) preventing zero-probability collapse.
    pub dirichlet_smoothing: f64,
    /// Maximum EM iterations.
    pub max_iterations: usize,
    /// Convergence tolerance on posterior L1 change across iterations.
    pub convergence_tol: f64,
}

impl Default for DawidSkeneEstimator {
    fn default() -> Self {
        Self {
            dirichlet_smoothing: 0.05,
            max_iterations: 50,
            convergence_tol: 1e-6,
        }
    }
}

impl DawidSkeneEstimator {
    /// Fits the Dawid-Skene latent class & confusion-matrix model over `annotations`.
    pub fn fit(&self, annotations: &[AgentAnnotation]) -> A2aResult<DawidSkeneReport> {
        if annotations.is_empty() {
            return Err(A2aError::Consensus(
                "DawidSkeneEstimator requires at least one annotation".to_owned(),
            ));
        }

        let items: Vec<String> = annotations
            .iter()
            .map(|a| a.item_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let agents: Vec<AgentId> = annotations
            .iter()
            .map(|a| a.agent_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let labels: Vec<String> = annotations
            .iter()
            .map(|a| a.label.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let n_items = items.len();
        let n_agents = agents.len();
        let k_classes = labels.len();
        if k_classes < 2 {
            // Trivial single-class unanimity.
            let only = &labels[0];
            let item_posteriors = items
                .iter()
                .map(|it| (it.clone(), BTreeMap::from([(only.clone(), 1.0)])))
                .collect();
            let map_labels = items.iter().map(|it| (it.clone(), only.clone())).collect();
            return Ok(DawidSkeneReport {
                item_posteriors,
                map_labels,
                class_priors: BTreeMap::from([(only.clone(), 1.0)]),
                agent_confusion_matrices: BTreeMap::new(),
                agent_reliability_diagonal: agents.into_iter().map(|a| (a, 1.0)).collect(),
                iterations: 1,
                log_likelihood: 0.0,
            });
        }

        let item_idx: BTreeMap<&str, usize> = items
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();
        let agent_idx: BTreeMap<&str, usize> = agents
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();
        let label_idx: BTreeMap<&str, usize> = labels
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();

        // `obs_counts[i][m][l]` = number of times agent `m` labeled item `i` as class `l`.
        let mut obs_by_item: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_items];
        let mut init_votes = vec![vec![self.dirichlet_smoothing; k_classes]; n_items];
        for ann in annotations {
            let i = item_idx[ann.item_id.as_str()];
            let m = agent_idx[ann.agent_id.as_str()];
            let l = label_idx[ann.label.as_str()];
            obs_by_item[i].push((m, l));
            init_votes[i][l] += 1.0;
        }

        // Initialize item responsibilities `t_post[i][c]` from smoothed empirical majority vote.
        let mut t_post = vec![vec![0.0_f64; k_classes]; n_items];
        for i in 0..n_items {
            let sum: f64 = init_votes[i].iter().sum::<f64>().max(1e-12);
            for c in 0..k_classes {
                t_post[i][c] = init_votes[i][c] / sum;
            }
        }

        let alpha = self.dirichlet_smoothing.max(1e-4);
        let mut priors = vec![1.0 / k_classes as f64; k_classes];
        // `confusion[m][true_c][obs_l]`
        let mut confusion = vec![vec![vec![1.0 / k_classes as f64; k_classes]; k_classes]; n_agents];
        let mut iterations = 0_usize;
        let mut log_likelihood = 0.0_f64;

        for iter_no in 0..self.max_iterations.max(3) {
            iterations = iter_no + 1;

            // M-Step: estimate class priors `p_c` and confusion matrices `pi^{(m)}_{c, l}`.
            for c in 0..k_classes {
                let mass: f64 = (0..n_items).map(|i| t_post[i][c]).sum();
                priors[c] = (mass + alpha) / (n_items as f64 + k_classes as f64 * alpha);
            }

            for m in 0..n_agents {
                for c in 0..k_classes {
                    // Mild diagonal prior (`2 * alpha` on diagonal vs `alpha` off-diagonal) breaks
                    // label-permutation symmetry in favor of aligned experts over adversarial inverters!
                    for l in 0..k_classes {
                        confusion[m][c][l] = if c == l { 2.0 * alpha } else { alpha };
                    }
                }
            }
            for (i, item_obs) in obs_by_item.iter().enumerate() {
                for &(m, obs_l) in item_obs {
                    for c in 0..k_classes {
                        confusion[m][c][obs_l] += t_post[i][c];
                    }
                }
            }
            for m in 0..n_agents {
                for c in 0..k_classes {
                    let row_sum: f64 = confusion[m][c].iter().sum::<f64>().max(1e-12);
                    for l in 0..k_classes {
                        confusion[m][c][l] /= row_sum;
                    }
                }
            }

            // E-Step: update `t_post[i][c]` in log-space for numerical stability.
            let mut max_delta = 0.0_f64;
            let mut ll_accum = 0.0_f64;

            for i in 0..n_items {
                let mut log_probs = vec![0.0_f64; k_classes];
                let mut max_lp = f64::NEG_INFINITY;
                for c in 0..k_classes {
                    let mut lp = priors[c].max(1e-15).ln();
                    for &(m, obs_l) in &obs_by_item[i] {
                        lp += confusion[m][c][obs_l].max(1e-15).ln();
                    }
                    log_probs[c] = lp;
                    if lp > max_lp {
                        max_lp = lp;
                    }
                }
                let sum_exp: f64 = log_probs.iter().map(|&lp| (lp - max_lp).exp()).sum();
                let log_norm = max_lp + sum_exp.max(1e-15).ln();
                ll_accum += log_norm;

                for c in 0..k_classes {
                    let new_p = (log_probs[c] - log_norm).exp().clamp(0.0, 1.0);
                    max_delta = max_delta.max((new_p - t_post[i][c]).abs());
                    t_post[i][c] = new_p;
                }
            }

            log_likelihood = ll_accum;
            if max_delta < self.convergence_tol {
                break;
            }
        }

        let mut item_posteriors = BTreeMap::new();
        let mut map_labels = BTreeMap::new();
        for (i, item_id) in items.iter().enumerate() {
            let mut dist = BTreeMap::new();
            let mut best_c = 0_usize;
            for (c, lbl) in labels.iter().enumerate() {
                dist.insert(lbl.clone(), t_post[i][c]);
                if t_post[i][c] > t_post[i][best_c] {
                    best_c = c;
                }
            }
            map_labels.insert(item_id.clone(), labels[best_c].clone());
            item_posteriors.insert(item_id.clone(), dist);
        }

        let class_priors = labels
            .iter()
            .enumerate()
            .map(|(c, lbl)| (lbl.clone(), priors[c]))
            .collect();

        let mut agent_confusion_matrices = BTreeMap::new();
        let mut agent_reliability_diagonal = BTreeMap::new();
        for (m, aid) in agents.iter().enumerate() {
            let mut mat = BTreeMap::new();
            let mut diag_sum = 0.0;
            for (c, true_lbl) in labels.iter().enumerate() {
                diag_sum += confusion[m][c][c];
                let row = labels
                    .iter()
                    .enumerate()
                    .map(|(l, obs_lbl)| (obs_lbl.clone(), confusion[m][c][l]))
                    .collect();
                mat.insert(true_lbl.clone(), row);
            }
            agent_reliability_diagonal.insert(aid.clone(), diag_sum / k_classes as f64);
            agent_confusion_matrices.insert(aid.clone(), mat);
        }

        Ok(DawidSkeneReport {
            item_posteriors,
            map_labels,
            class_priors,
            agent_confusion_matrices,
            agent_reliability_diagonal,
            iterations,
            log_likelihood,
        })
    }
}

/// Post-hoc Platt / Temperature-Scaling Confidence Calibrator (`p_cal = sigmoid(logit(p_raw) / T)`)
/// minimizing empirical Negative Log-Likelihood (NLL) and Brier score over historical agent predictions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemperatureCalibrator {
    temperature: f64,
    history: Vec<(f64, bool)>,
}

impl Default for TemperatureCalibrator {
    fn default() -> Self {
        Self::new()
    }
}

impl TemperatureCalibrator {
    /// Creates an identity-calibrated (`T = 1.0`) [`TemperatureCalibrator`].
    pub fn new() -> Self {
        Self {
            temperature: 1.0,
            history: Vec::new(),
        }
    }

    /// Learned temperature `T > 0` (`T > 1.0` softens overconfident agents; `T < 1.0` sharpens underconfident agents).
    pub fn temperature(&self) -> f64 {
        self.temperature
    }

    /// Records a historical `(raw_confidence, was_correct)` observation and re-optimizes `T`.
    pub fn observe_and_refit(&mut self, raw_confidence: f64, was_correct: bool) {
        self.history
            .push((raw_confidence.clamp(1e-4, 1.0 - 1e-4), was_correct));
        if self.history.len() >= 4 {
            self.fit_temperature();
        }
    }

    /// Transforms an uncalibrated `raw_confidence` in `[0.0, 1.0]` using the fitted temperature `T`.
    pub fn calibrate(&self, raw_confidence: f64) -> f64 {
        let p = raw_confidence.clamp(1e-4, 1.0 - 1e-4);
        let logit = (p / (1.0 - p)).ln();
        sigmoid(logit / self.temperature.max(0.05))
    }

    /// Empirical Brier calibration error `mean((calibrate(p_i) - y_i)^2)` on recorded history.
    pub fn empirical_brier_score(&self) -> f64 {
        if self.history.is_empty() {
            return 0.08;
        }
        let sum_sq: f64 = self
            .history
            .iter()
            .map(|&(raw_p, ok)| {
                let target = if ok { 1.0 } else { 0.0 };
                let diff = self.calibrate(raw_p) - target;
                diff * diff
            })
            .sum();
        sum_sq / self.history.len() as f64
    }

    /// Optimizes `log_t = ln(T)` via Newton-guarded gradient descent on binary cross-entropy NLL.
    fn fit_temperature(&mut self) {
        let mut log_t = self.temperature.ln();
        let lr = 0.08;
        for _ in 0..60 {
            let t = log_t.exp().clamp(0.10, 10.0);
            let mut grad = 0.0;
            for &(raw_p, ok) in &self.history {
                let z = (raw_p / (1.0 - raw_p)).ln();
                let scaled = z / t;
                let pred = sigmoid(scaled);
                let y = if ok { 1.0 } else { 0.0 };
                // d(NLL)/d(log_t) = (pred - y) * (-z / t)
                grad += (pred - y) * (-scaled);
            }
            grad /= self.history.len() as f64;
            // Mild L2 prior pulling `log_t` gently toward `0` (`T = 1`) on small sample sizes.
            grad += 0.01 * log_t;
            if grad.abs() < 1e-6 {
                break;
            }
            log_t = (log_t - lr * grad).clamp((-2.3_f64).max(-3.0), 2.3);
        }
        self.temperature = log_t.exp().clamp(0.10, 10.0);
    }
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        let e = (-x).exp();
        1.0 / (1.0 + e)
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}
