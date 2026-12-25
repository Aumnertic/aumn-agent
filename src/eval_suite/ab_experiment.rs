use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::eval_suite::bootstrap_ci::{
    BootstrapInterval, MultipleTestingMethod, PermutationTestResult, adjust_p_values,
    paired_bca_bootstrap_ci, paired_permutation_test, required_sample_size_per_arm,
};
use crate::eval_suite::error::{EvalResult, EvalSuiteError};
use crate::eval_suite::hypothesis::{
    MannWhitneyResult, McNemarResult, WelchTTestResult, WilcoxonSignedRankResult,
    mann_whitney_u_test, mcnemar_paired_test, welch_t_test, wilcoxon_signed_rank_test,
};
use crate::eval_suite::reliability::DistributionSummary;
use crate::eval_suite::transcript::TrialExecutionResult;

/// Paired per-task evaluation measurements comparing a baseline arm against a candidate arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedTaskObservation {
    pub task_id: String,
    pub baseline_score: f64,
    pub candidate_score: f64,
    pub baseline_passed: bool,
    pub candidate_passed: bool,
    pub baseline_cost_usd: f64,
    pub candidate_cost_usd: f64,
    pub baseline_latency_ms: f64,
    pub candidate_latency_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbExperimentConfig {
    pub experiment_id: String,
    pub baseline_name: String,
    pub candidate_name: String,
    pub alpha: f64,
    pub confidence_level: f64,
    pub target_power: f64,
    pub min_practical_score_lift: f64,
    pub max_allowed_cost_ratio: f64,
    pub max_allowed_p95_latency_increase_ms: f64,
    pub multiple_testing: MultipleTestingMethod,
    pub bootstrap_resamples: usize,
    pub permutation_iters: usize,
    pub seed: u64,
}

impl Default for AbExperimentConfig {
    fn default() -> Self {
        Self {
            experiment_id: "ab-prompt-exp".to_string(),
            baseline_name: "baseline".to_string(),
            candidate_name: "candidate".to_string(),
            alpha: 0.05,
            confidence_level: 0.95,
            target_power: 0.80,
            min_practical_score_lift: 0.02,
            max_allowed_cost_ratio: 1.50,
            max_allowed_p95_latency_increase_ms: 500.0,
            multiple_testing: MultipleTestingMethod::BenjaminiHochbergFdr,
            bootstrap_resamples: 1_000,
            permutation_iters: 2_000,
            seed: 0xAB00_2026_0005,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum ExperimentDecision {
    ShipCandidate {
        summary: String,
    },
    KeepBaseline {
        summary: String,
    },
    BlockedByGuardrail {
        breaches: Vec<String>,
    },
    InconclusiveCollectMoreSamples {
        recommended_n_per_arm: usize,
        summary: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbExperimentReport {
    pub experiment_id: String,
    pub baseline_name: String,
    pub candidate_name: String,
    pub paired_tasks: usize,
    pub baseline_mean_score: f64,
    pub candidate_mean_score: f64,
    pub score_lift: f64,
    pub baseline_pass_rate: f64,
    pub candidate_pass_rate: f64,
    pub welch_t: WelchTTestResult,
    pub mann_whitney: MannWhitneyResult,
    pub wilcoxon_signed: WilcoxonSignedRankResult,
    pub mcnemar_pass: McNemarResult,
    pub permutation: PermutationTestResult,
    pub score_diff_bca_ci: BootstrapInterval,
    pub cost_diff_bca_ci: BootstrapInterval,
    pub latency_diff_bca_ci: BootstrapInterval,
    pub baseline_latency: DistributionSummary,
    pub candidate_latency: DistributionSummary,
    /// Multi-metric adjusted p-values `[score_permutation, pass_mcnemar, cost_welch, latency_welch]`.
    pub adjusted_p_values: BTreeMap<String, f64>,
    pub guardrail_breaches: Vec<String>,
    pub decision: ExperimentDecision,
}

/// Statistical A/B comparison engine pairing baseline vs candidate runs and computing rigorous shipping decisions.
pub struct AbExperimentEngine {
    pub config: AbExperimentConfig,
}

impl AbExperimentEngine {
    pub fn new(config: AbExperimentConfig) -> Self {
        Self { config }
    }

    /// Pairs two `BenchmarkRunner` trial result slices by `(task_id, trial_index)` and runs the full statistical suite.
    pub fn compare_trial_runs(
        &self,
        baseline_trials: &[TrialExecutionResult],
        candidate_trials: &[TrialExecutionResult],
    ) -> EvalResult<AbExperimentReport> {
        let mut base_map: BTreeMap<(String, usize), &TrialExecutionResult> = BTreeMap::new();
        for t in baseline_trials {
            base_map.insert((t.spec.task_id.clone(), t.spec.trial_index), t);
        }

        let mut paired = Vec::new();
        for cand in candidate_trials {
            let key = (cand.spec.task_id.clone(), cand.spec.trial_index);
            if let Some(base) = base_map.get(&key) {
                paired.push(PairedTaskObservation {
                    task_id: format!("{}#{}", cand.spec.task_id, cand.spec.trial_index),
                    baseline_score: base.summary.score,
                    candidate_score: cand.summary.score,
                    baseline_passed: base.summary.passed,
                    candidate_passed: cand.summary.passed,
                    baseline_cost_usd: base.transcript.total_cost_usd,
                    candidate_cost_usd: cand.transcript.total_cost_usd,
                    baseline_latency_ms: base.transcript.total_wall_latency_ms,
                    candidate_latency_ms: cand.transcript.total_wall_latency_ms,
                });
            }
        }

        self.analyze_paired_observations(&paired)
    }

    pub fn analyze_paired_observations(
        &self,
        observations: &[PairedTaskObservation],
    ) -> EvalResult<AbExperimentReport> {
        if observations.len() < 3 {
            return Err(EvalSuiteError::Statistics {
                reason: format!(
                    "AbExperimentEngine requires >= 3 paired task observations, got {}",
                    observations.len()
                ),
            });
        }

        let n = observations.len();
        let scores_a: Vec<f64> = observations.iter().map(|o| o.baseline_score).collect();
        let scores_b: Vec<f64> = observations.iter().map(|o| o.candidate_score).collect();
        let pass_a: Vec<bool> = observations.iter().map(|o| o.baseline_passed).collect();
        let pass_b: Vec<bool> = observations.iter().map(|o| o.candidate_passed).collect();
        let cost_a: Vec<f64> = observations.iter().map(|o| o.baseline_cost_usd).collect();
        let cost_b: Vec<f64> = observations.iter().map(|o| o.candidate_cost_usd).collect();
        let lat_a: Vec<f64> = observations.iter().map(|o| o.baseline_latency_ms).collect();
        let lat_b: Vec<f64> = observations.iter().map(|o| o.candidate_latency_ms).collect();

        let welch_t = welch_t_test(&scores_a, &scores_b)?;
        let mann_whitney = mann_whitney_u_test(&scores_a, &scores_b)?;
        let wilcoxon_signed = wilcoxon_signed_rank_test(&scores_a, &scores_b)?;
        let mcnemar_pass = mcnemar_paired_test(&pass_a, &pass_b)?;
        let permutation = paired_permutation_test(
            &scores_a,
            &scores_b,
            self.config.permutation_iters,
            self.config.seed,
        )?;

        let score_diff_bca_ci = paired_bca_bootstrap_ci(
            &scores_a,
            &scores_b,
            self.config.confidence_level,
            self.config.bootstrap_resamples,
            self.config.seed ^ 0x11,
        )?;
        let cost_diff_bca_ci = paired_bca_bootstrap_ci(
            &cost_a,
            &cost_b,
            self.config.confidence_level,
            self.config.bootstrap_resamples,
            self.config.seed ^ 0x22,
        )?;
        let latency_diff_bca_ci = paired_bca_bootstrap_ci(
            &lat_a,
            &lat_b,
            self.config.confidence_level,
            self.config.bootstrap_resamples,
            self.config.seed ^ 0x33,
        )?;

        let cost_welch = welch_t_test(&cost_a, &cost_b)?;
        let lat_welch = welch_t_test(&lat_a, &lat_b)?;

        let raw_ps = [
            permutation.two_sided_p_value,
            mcnemar_pass.two_sided_p_value,
            cost_welch.two_sided_p_value,
            lat_welch.two_sided_p_value,
        ];
        let adj_ps = adjust_p_values(&raw_ps, self.config.multiple_testing);
        let mut adjusted_p_values = BTreeMap::new();
        adjusted_p_values.insert("score_permutation".to_string(), adj_ps[0]);
        adjusted_p_values.insert("pass_rate_mcnemar".to_string(), adj_ps[1]);
        adjusted_p_values.insert("cost_welch".to_string(), adj_ps[2]);
        adjusted_p_values.insert("latency_welch".to_string(), adj_ps[3]);

        let baseline_latency = DistributionSummary::from_samples(&lat_a);
        let candidate_latency = DistributionSummary::from_samples(&lat_b);

        // Guardrail checks (cost ratio & p95 latency regression)
        let mut guardrail_breaches = Vec::new();
        let mean_cost_a = cost_a.iter().sum::<f64>() / n as f64;
        let mean_cost_b = cost_b.iter().sum::<f64>() / n as f64;
        if mean_cost_a > 1e-9 {
            let ratio = mean_cost_b / mean_cost_a;
            if ratio > self.config.max_allowed_cost_ratio + 1e-9 {
                guardrail_breaches.push(format!(
                    "cost ratio {ratio:.2}x exceeded max_allowed_cost_ratio {:.2}x",
                    self.config.max_allowed_cost_ratio
                ));
            }
        }
        let p95_delta = candidate_latency.p95 - baseline_latency.p95;
        if p95_delta > self.config.max_allowed_p95_latency_increase_ms + 1e-9 {
            guardrail_breaches.push(format!(
                "p95 latency increased by +{p95_delta:.1}ms (limit +{:.1}ms)",
                self.config.max_allowed_p95_latency_increase_ms
            ));
        }

        let baseline_pass_rate = pass_a.iter().filter(|&&p| p).count() as f64 / n as f64;
        let candidate_pass_rate = pass_b.iter().filter(|&&p| p).count() as f64 / n as f64;
        let score_lift = welch_t.mean_diff_b_minus_a;

        let decision = if !guardrail_breaches.is_empty() {
            ExperimentDecision::BlockedByGuardrail {
                breaches: guardrail_breaches.clone(),
            }
        } else if score_lift < 0.0
            && (permutation.two_sided_p_value <= self.config.alpha
                || score_diff_bca_ci.bca_high <= 0.0)
        {
            ExperimentDecision::KeepBaseline {
                summary: format!(
                    "candidate regressed by {:.3} (BCa CI [{:.3}, {:.3}], p={:.4})",
                    score_lift,
                    score_diff_bca_ci.bca_low,
                    score_diff_bca_ci.bca_high,
                    permutation.two_sided_p_value
                ),
            }
        } else if score_lift >= self.config.min_practical_score_lift
            && score_diff_bca_ci.bca_low > 0.0
            && permutation.two_sided_p_value <= self.config.alpha
        {
            ExperimentDecision::ShipCandidate {
                summary: format!(
                    "statistically & practically significant lift +{:.3} (BCa CI [{:.3}, {:.3}], p={:.4}, Cliff's delta={:.2})",
                    score_lift,
                    score_diff_bca_ci.bca_low,
                    score_diff_bca_ci.bca_high,
                    permutation.two_sided_p_value,
                    mann_whitney.cliffs_delta
                ),
            }
        } else if score_lift.abs() < self.config.min_practical_score_lift
            && score_diff_bca_ci.bca_high < self.config.min_practical_score_lift
        {
            ExperimentDecision::KeepBaseline {
                summary: format!(
                    "effect +{:.3} practically negligible (upper BCa CI {:.3} < MDE {:.3})",
                    score_lift, score_diff_bca_ci.bca_high, self.config.min_practical_score_lift
                ),
            }
        } else {
            let diffs: Vec<f64> = scores_a
                .iter()
                .zip(scores_b.iter())
                .map(|(&a, &b)| b - a)
                .collect();
            let d_mean = diffs.iter().sum::<f64>() / n as f64;
            let d_sd = (diffs.iter().map(|x| (x - d_mean).powi(2)).sum::<f64>()
                / (n - 1) as f64)
                .sqrt()
                .max(0.05);
            let mde = self.config.min_practical_score_lift.max(0.01);
            let rec_n = required_sample_size_per_arm(
                d_sd,
                mde,
                self.config.alpha,
                self.config.target_power,
                true,
            )
            .unwrap_or(n * 2);
            ExperimentDecision::InconclusiveCollectMoreSamples {
                recommended_n_per_arm: rec_n.max(n + 5),
                summary: format!(
                    "lift +{:.3} inconclusive at alpha={:.2} (p={:.4}, BCa CI [{:.3}, {:.3}])",
                    score_lift,
                    self.config.alpha,
                    permutation.two_sided_p_value,
                    score_diff_bca_ci.bca_low,
                    score_diff_bca_ci.bca_high
                ),
            }
        };

        Ok(AbExperimentReport {
            experiment_id: self.config.experiment_id.clone(),
            baseline_name: self.config.baseline_name.clone(),
            candidate_name: self.config.candidate_name.clone(),
            paired_tasks: n,
            baseline_mean_score: welch_t.mean_a,
            candidate_mean_score: welch_t.mean_b,
            score_lift,
            baseline_pass_rate,
            candidate_pass_rate,
            welch_t,
            mann_whitney,
            wilcoxon_signed,
            mcnemar_pass,
            permutation,
            score_diff_bca_ci,
            cost_diff_bca_ci,
            latency_diff_bca_ci,
            baseline_latency,
            candidate_latency,
            adjusted_p_values,
            guardrail_breaches,
            decision,
        })
    }
}

impl AbExperimentReport {
    pub fn render_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!(
            "# A/B Experiment Report: `{}` (`{}` vs `{}`)\n\n",
            self.experiment_id, self.baseline_name, self.candidate_name
        ));
        md.push_str(&format!("- **Paired Tasks**: `{}`\n", self.paired_tasks));
        md.push_str(&format!(
            "- **Mean Score**: `{:.3}` -> `{:.3}` (Lift `{:+.3}`, 95% BCa CI `[{:+.3}, {:+.3}]`)\n",
            self.baseline_mean_score,
            self.candidate_mean_score,
            self.score_lift,
            self.score_diff_bca_ci.bca_low,
            self.score_diff_bca_ci.bca_high
        ));
        md.push_str(&format!(
            "- **Pass Rate**: `{:.1}%` -> `{:.1}%` (McNemar p=`{:.4}`)\n",
            self.baseline_pass_rate * 100.0,
            self.candidate_pass_rate * 100.0,
            self.mcnemar_pass.two_sided_p_value
        ));
        md.push_str(&format!(
            "- **Hypothesis Tests**: Welch t=`{:.3}` (df=`{:.1}`, p=`{:.4}`, Hedges g=`{:.2}`) | Mann-Whitney U=`{:.1}` (p=`{:.4}`, Cliff's delta=`{:.2}`) | Permutation p=`{:.4}`\n",
            self.welch_t.t_statistic,
            self.welch_t.degrees_of_freedom,
            self.welch_t.two_sided_p_value,
            self.welch_t.hedges_g,
            self.mann_whitney.u_statistic_b,
            self.mann_whitney.two_sided_p_value,
            self.mann_whitney.cliffs_delta,
            self.permutation.two_sided_p_value,
        ));
        md.push_str(&format!("- **Decision**: `{:?}`\n", self.decision));
        md
    }
}
